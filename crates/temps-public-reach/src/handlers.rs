// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `/system/public-reach`: whether the internet reaches this instance on
//! ports 80 and 443, measured by the configured reachability observer.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post, put};
use axum::{Extension, Json, Router};
use serde::{Deserialize, Serialize};
use temps_authz::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use temps_core::{AuditContext, AuditLogger, AuditOperation, RequestMetadata};
use tracing::error;
use utoipa::{OpenApi, ToSchema};

use crate::error::PublicReachError;
use crate::protocol::PortOutcome;
use crate::service::{
    PortReach, PortReachState, PublicReachMeasurement, PublicReachService, PublicReachStatus,
};

pub struct PublicReachAppState {
    pub service: Arc<PublicReachService>,
    pub audit: Arc<dyn AuditLogger>,
}

impl From<PublicReachError> for Problem {
    fn from(error: PublicReachError) -> Self {
        match &error {
            PublicReachError::NotConfigured => problemdetails::new(StatusCode::CONFLICT)
                .with_title("No reachability observer is configured")
                .with_detail(error.to_string()),
            PublicReachError::ProxyNotInProcess => problemdetails::new(StatusCode::CONFLICT)
                .with_title("The proxy runs in another process")
                .with_detail(error.to_string()),
            PublicReachError::Busy { .. } => problemdetails::new(StatusCode::CONFLICT)
                .with_title("A measurement is already running")
                .with_detail(error.to_string()),
            PublicReachError::InvalidObserverUrl { .. } => {
                problemdetails::new(StatusCode::BAD_REQUEST)
                    .with_title("Invalid reachability observer URL")
                    .with_detail(error.to_string())
            }
            PublicReachError::Settings { .. } => {
                error!(error = %error, "Public reachability settings failed");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Could not access the instance settings")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// Set or clear the observer.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct SetObserverRequest {
    /// `https` URL of the observer; `null` or empty clears it.
    pub observer_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct ObserverChangedAudit {
    context: AuditContext,
    old_observer_url: Option<String>,
    new_observer_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct MeasuredAudit {
    context: AuditContext,
    measured: bool,
    ports: Vec<(u16, PortReachState)>,
}

macro_rules! impl_audit_operation {
    ($ty:ty, $op:literal) => {
        impl AuditOperation for $ty {
            fn operation_type(&self) -> String {
                $op.to_string()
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
    };
}

impl_audit_operation!(ObserverChangedAudit, "PUBLIC_REACH_OBSERVER_CHANGED");
impl_audit_operation!(MeasuredAudit, "PUBLIC_REACH_MEASURED");

fn audit_context(auth: &temps_authz::AuthContext, metadata: &RequestMetadata) -> AuditContext {
    AuditContext {
        user_id: auth.user_id(),
        ip_address: Some(metadata.ip_address.clone()),
        user_agent: metadata.user_agent.clone(),
    }
}

/// Whether public reachability can be measured, and the latest result.
///
/// `configured` is `false` when no observer URL is set, or when the proxy
/// that serves ports 80 and 443 runs in another process; `reason` says
/// which and `setup_path` where to fix it. `last_measurement` is the latest
/// result since this server started. An observer that could not measure
/// yields `measured: false` with its reason, never a port marked reachable
/// or blocked.
#[utoipa::path(
    get,
    path = "/system/public-reach",
    tag = "Platform",
    operation_id = "getPublicReach",
    responses(
        (status = 200, description = "Whether the internet reaches this instance", body = PublicReachStatus),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The instance settings could not be read"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_public_reach(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<PublicReachAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsRead);
    Ok(Json(state.service.status().await?))
}

/// Measure now: the observer connects back to this server on ports 80 and
/// 443 and the proxy answers it with one-time nonces.
#[utoipa::path(
    post,
    path = "/system/public-reach/measure",
    tag = "Platform",
    operation_id = "measurePublicReach",
    responses(
        (status = 200, description = "The measurement, measured or not", body = PublicReachMeasurement),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 409, description = "No observer is configured, the proxy runs in another process, or a measurement is already running"),
        (status = 500, description = "The instance settings could not be read"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn measure_public_reach(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<PublicReachAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    let measurement = state.service.measure().await?;
    let audit = MeasuredAudit {
        context: audit_context(&auth, &metadata),
        measured: measurement.measured,
        ports: measurement
            .ports
            .iter()
            .map(|p| (p.port, p.state))
            .collect(),
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for a public reachability measurement: {}",
            e
        );
    }
    Ok(Json(measurement))
}

/// Set or clear the reachability observer. The URL must be `https`, with
/// no credentials, query or fragment, on a name or public address.
#[utoipa::path(
    put,
    path = "/system/public-reach/observer",
    tag = "Platform",
    operation_id = "setPublicReachObserver",
    request_body = SetObserverRequest,
    responses(
        (status = 200, description = "The capability after the change", body = PublicReachStatus),
        (status = 400, description = "Invalid observer URL"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The instance settings could not be saved"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn set_public_reach_observer(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<PublicReachAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Json(request): Json<SetObserverRequest>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, SettingsWrite);
    // The previous URL comes from the same locked write, so overlapping
    // changes are each audited against the value they actually replaced.
    let change = state
        .service
        .set_observer_url(request.observer_url.as_deref())
        .await?;
    let audit = ObserverChangedAudit {
        context: audit_context(&auth, &metadata),
        old_observer_url: change.previous,
        new_observer_url: change.current,
    };
    if let Err(e) = state.audit.create_audit_log(&audit).await {
        error!(
            "Failed to create audit log for a reachability observer change: {}",
            e
        );
    }
    Ok(Json(state.service.status().await?))
}

pub fn routes() -> Router<Arc<PublicReachAppState>> {
    Router::new()
        .route("/system/public-reach", get(get_public_reach))
        .route("/system/public-reach/measure", post(measure_public_reach))
        .route(
            "/system/public-reach/observer",
            put(set_public_reach_observer),
        )
}

#[derive(OpenApi)]
#[openapi(
    paths(get_public_reach, measure_public_reach, set_public_reach_observer),
    components(schemas(
        PublicReachStatus,
        PublicReachMeasurement,
        PortReach,
        PortReachState,
        PortOutcome,
        SetObserverRequest
    ))
)]
pub struct PublicReachApiDoc;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Unmeasured;
    use crate::protocol::{MeasureRequest, MeasureResponse, PortResult};
    use crate::service::{Observe, ReachSettings};
    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::{HeaderMap, Request};
    use std::sync::Mutex;
    use temps_authz::{AuthContext, Permission, Role};
    use temps_core::public_reach::{ReachChallenges, REACH_CHALLENGE_PREFIX};
    use tower::ServiceExt;
    use url::Url;

    struct Settings(Mutex<Option<String>>);

    #[async_trait]
    impl ReachSettings for Settings {
        async fn observer_url(&self) -> Result<Option<String>, PublicReachError> {
            Ok(self.0.lock().unwrap().clone())
        }
        async fn external_url(&self) -> Result<Option<String>, PublicReachError> {
            Ok(Some("https://console.example.com".into()))
        }
        async fn set_observer_url(
            &self,
            url: Option<String>,
        ) -> Result<Option<String>, PublicReachError> {
            Ok(std::mem::replace(&mut *self.0.lock().unwrap(), url))
        }
    }

    struct Observer(Arc<ReachChallenges>);

    #[async_trait]
    impl Observe for Observer {
        async fn measure(
            &self,
            _observer: &Url,
            request: &MeasureRequest,
        ) -> Result<MeasureResponse, Unmeasured> {
            let ports = request
                .challenges
                .iter()
                .map(|challenge| PortResult {
                    port: challenge.port,
                    outcome: match self
                        .0
                        .answer(&format!("{REACH_CHALLENGE_PREFIX}{}", challenge.token))
                    {
                        Some(nonce) if nonce == challenge.nonce => PortOutcome::Reachable,
                        _ => PortOutcome::WrongAnswer,
                    },
                })
                .collect();
            Ok(MeasureResponse { ports })
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<String>>);

    #[async_trait]
    impl AuditLogger for Recorder {
        async fn create_audit_log(
            &self,
            operation: &dyn AuditOperation,
        ) -> temps_core::AuditResult<()> {
            self.0.lock().unwrap().push(format!(
                "{} {}",
                operation.operation_type(),
                operation.serialize()?
            ));
            Ok(())
        }
    }

    fn app(observer_url: Option<&str>) -> (Router, Arc<Recorder>) {
        let store = ReachChallenges::new();
        let service = Arc::new(PublicReachService::new(
            Arc::new(Settings(Mutex::new(observer_url.map(str::to_string)))),
            Arc::new(Observer(store.clone())),
            Some(store),
        ));
        let audit = Arc::new(Recorder::default());
        let state = Arc::new(PublicReachAppState {
            service,
            audit: audit.clone(),
        });
        (routes().with_state(state), audit)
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

    fn key(permissions: Vec<Permission>) -> AuthContext {
        AuthContext::new_api_key(user(), None, Some(permissions), "test-key".to_string(), 7)
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "192.0.2.10".to_string(),
            user_agent: "temps-tests/1.0".to_string(),
            headers: HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "https://console.example.com".to_string(),
            scheme: "https".to_string(),
            host: "console.example.com".to_string(),
            is_secure: true,
        }
    }

    async fn send(
        app: Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
        auth: Option<AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let mut builder = Request::builder().method(method).uri(uri);
        if body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut request = builder
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        request.extensions_mut().insert(metadata());
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = app.oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    const OBSERVER_BODY: &str = r#"{"observer_url":"https://observer.example.com"}"#;

    #[tokio::test]
    async fn every_endpoint_requires_authentication() {
        for (method, uri, body) in [
            ("GET", "/system/public-reach", None),
            ("POST", "/system/public-reach/measure", None),
            ("PUT", "/system/public-reach/observer", Some(OBSERVER_BODY)),
        ] {
            let (status, _) = send(app(None).0, method, uri, body, None).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn reading_needs_settings_read_and_changing_needs_settings_write() {
        let outsider = || key(vec![Permission::ProjectsRead]);
        let reader = || key(vec![Permission::SettingsRead]);
        let (status, _) = send(
            app(None).0,
            "GET",
            "/system/public-reach",
            None,
            Some(outsider()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, _) = send(
            app(None).0,
            "GET",
            "/system/public-reach",
            None,
            Some(reader()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        for (method, uri, body) in [
            ("POST", "/system/public-reach/measure", None),
            ("PUT", "/system/public-reach/observer", Some(OBSERVER_BODY)),
        ] {
            let (app, audit) = app(Some("https://observer.example.com"));
            let (status, body) = send(app, method, uri, body, Some(reader())).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {body}");
            assert!(audit.0.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn unconfigured_status_onboards_and_measuring_is_a_conflict() {
        let admin = || AuthContext::new_session(user(), Role::Admin);
        let (status, body) = send(
            app(None).0,
            "GET",
            "/system/public-reach",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["configured"], false);
        assert_eq!(body["setup_path"], "/settings#public-reach");
        assert!(body["reason"]
            .as_str()
            .unwrap()
            .contains("no reachability observer"));

        let (status, body) = send(
            app(None).0,
            "POST",
            "/system/public-reach/measure",
            None,
            Some(admin()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["title"], "No reachability observer is configured");
        assert!(body["detail"].as_str().unwrap().contains("observer"));
    }

    #[tokio::test]
    async fn measuring_returns_per_port_results_and_is_audited() {
        let (app, audit) = app(Some("https://observer.example.com"));
        let admin = AuthContext::new_session(user(), Role::Admin);
        let (status, body) = send(
            app,
            "POST",
            "/system/public-reach/measure",
            None,
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["measured"], true);
        assert_eq!(body["ports"][0]["port"], 80);
        assert_eq!(body["ports"][0]["state"], "reachable");
        assert_eq!(body["ports"][1]["port"], 443);
        assert_eq!(body["ports"][1]["outcome"], "reachable");
        let records = audit.0.lock().unwrap().clone();
        assert_eq!(records.len(), 1);
        assert!(records[0].starts_with("PUBLIC_REACH_MEASURED"));
    }

    #[tokio::test]
    async fn an_invalid_observer_url_is_a_problem_400_and_nothing_is_audited() {
        let (app, audit) = app(None);
        let admin = AuthContext::new_session(user(), Role::Admin);
        let (status, body) = send(
            app,
            "PUT",
            "/system/public-reach/observer",
            Some(r#"{"observer_url":"http://169.254.169.254/"}"#),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["title"], "Invalid reachability observer URL");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains("must use https"), "{detail}");
        assert!(audit.0.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn setting_the_observer_is_audited_with_old_and_new_values() {
        let (app, audit) = app(None);
        let admin = AuthContext::new_session(user(), Role::Admin);
        let (status, body) = send(
            app,
            "PUT",
            "/system/public-reach/observer",
            Some(OBSERVER_BODY),
            Some(admin),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["configured"], true);
        assert_eq!(body["observer_url"], "https://observer.example.com/");
        let records = audit.0.lock().unwrap().clone();
        assert_eq!(records.len(), 1);
        assert!(records[0].starts_with("PUBLIC_REACH_OBSERVER_CHANGED"));
        assert!(records[0].contains("https://observer.example.com/"));
    }

    #[test]
    fn every_error_maps_to_its_status() {
        let status = |error: PublicReachError| Problem::from(error).status_code;
        assert_eq!(
            status(PublicReachError::NotConfigured),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(PublicReachError::ProxyNotInProcess),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(PublicReachError::Busy {
                source: temps_core::public_reach::ReachChallengeError::Full { pending: 8, max: 8 }
            }),
            StatusCode::CONFLICT
        );
        assert_eq!(
            status(PublicReachError::InvalidObserverUrl {
                url: "x".into(),
                reason: "y".into()
            }),
            StatusCode::BAD_REQUEST
        );
    }
}
