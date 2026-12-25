// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `GET /system/control-plane-reach`: whether deployed containers reach
//! this Temps instance, for the console, the CLI and agents.

use std::sync::Arc;

use axum::{extract::State, http::StatusCode, response::IntoResponse, routing::get, Json, Router};
use temps_authz::{permission_guard, RequireAuth};
use temps_core::problemdetails::{self, Problem};
use utoipa::OpenApi;

use super::{
    ControlPlaneReach, ControlPlaneReachCause, ControlPlaneReachError, ControlPlaneReachState,
    ControlPlaneReachStatus,
};

pub struct ControlPlaneReachAppState {
    pub reach: Arc<ControlPlaneReach>,
}

impl From<ControlPlaneReachError> for Problem {
    fn from(error: ControlPlaneReachError) -> Self {
        match &error {
            ControlPlaneReachError::Settings { .. } => {
                tracing::error!(error = %error, "Could not report whether containers reach Temps");
                problemdetails::new(StatusCode::INTERNAL_SERVER_ERROR)
                    .with_title("Could not read the instance settings")
                    .with_detail(error.to_string())
            }
        }
    }
}

/// Whether deployed containers can reach this Temps instance.
///
/// Every deployment is given `TEMPS_API_URL`; its telemetry and error
/// reports go to the same address. `state` is `not_reachable` when that
/// address cannot work from a container (no external URL is set, or it is a
/// name for "this machine") or when a connection tried from inside a
/// running container did not open; `reason` says which, and `fix` and
/// `setup_path` say what to change. `unknown` means nothing could be tried
/// yet, which is normal before the first deployment.
#[utoipa::path(
    get,
    path = "/system/control-plane-reach",
    tag = "Alarms",
    operation_id = "getControlPlaneReach",
    responses(
        (status = 200, description = "Whether deployed containers reach this Temps instance", body = ControlPlaneReachStatus),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 500, description = "The instance settings could not be read"),
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_control_plane_reach(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<ControlPlaneReachAppState>>,
) -> Result<impl IntoResponse, Problem> {
    permission_guard!(auth, DeploymentsRead);
    let status = state.reach.status().await.map_err(Problem::from)?;
    Ok(Json(status))
}

pub fn routes() -> Router<Arc<ControlPlaneReachAppState>> {
    Router::new().route("/system/control-plane-reach", get(get_control_plane_reach))
}

#[derive(OpenApi)]
#[openapi(
    paths(get_control_plane_reach),
    components(schemas(
        ControlPlaneReachStatus,
        ControlPlaneReachState,
        ControlPlaneReachCause
    ))
)]
pub struct ControlPlaneReachApiDoc;

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::body::Body;
    use axum::http::Request;
    use chrono::Utc;
    use temps_deployer::control_plane_reach::ContainerConnect;
    use tower::ServiceExt;

    use temps_core::workload_api_address::WorkloadApiAddress;

    use super::super::{
        ApiAddressSource, ContainerVantage, HostLookup, OpenReachAlarm, ReachAlarm,
    };
    use super::*;
    use crate::alarm_service::AlarmError;

    struct Url(Result<(String, bool), String>);
    #[async_trait]
    impl ApiAddressSource for Url {
        async fn address(&self) -> Result<WorkloadApiAddress, String> {
            let (base, configured) = self.0.clone()?;
            Ok(WorkloadApiAddress::from_base_url(&base, configured))
        }
    }
    struct NothingRunning;
    #[async_trait]
    impl ContainerVantage for NothingRunning {
        async fn running_container(&self) -> Option<String> {
            None
        }
        async fn docker_host(&self) -> Option<std::net::IpAddr> {
            None
        }
        async fn connect(&self, _: &[SocketAddr], _: Duration) -> ContainerConnect {
            ContainerConnect::NoContainer
        }
    }
    struct NoLookup;
    #[async_trait]
    impl HostLookup for NoLookup {
        async fn lookup(&self, _: &str, _: u16) -> Result<Vec<SocketAddr>, String> {
            Ok(Vec::new())
        }
    }
    struct NoAlarm;
    #[async_trait]
    impl ReachAlarm for NoAlarm {
        async fn open(&self) -> Result<Option<OpenReachAlarm>, AlarmError> {
            Ok(None)
        }
        async fn raise(&self, _: &str, _: String, _: serde_json::Value) -> Result<(), AlarmError> {
            Ok(())
        }
        async fn clear(&self) -> Result<(), AlarmError> {
            Ok(())
        }
    }

    fn user() -> temps_entities::users::Model {
        temps_entities::users::Model {
            id: 1,
            name: "Test".into(),
            email: "test@example.com".into(),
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
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    async fn call(
        url: Result<(String, bool), String>,
        auth: Option<temps_authz::AuthContext>,
    ) -> (StatusCode, serde_json::Value) {
        let state = Arc::new(ControlPlaneReachAppState {
            reach: Arc::new(ControlPlaneReach::new(
                Arc::new(Url(url)),
                Arc::new(NothingRunning),
                Arc::new(NoLookup),
                Arc::new(NoAlarm),
            )),
        });
        let mut request = Request::builder()
            .uri("/system/control-plane-reach")
            .body(Body::empty())
            .unwrap();
        if let Some(auth) = auth {
            request.extensions_mut().insert(auth);
        }
        let response = routes().with_state(state).oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    fn unset() -> Result<(String, bool), String> {
        Ok(("http://localho.st".to_string(), false))
    }

    #[tokio::test]
    async fn it_requires_authentication_and_deployments_read() {
        let (status, _) = call(unset(), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let without_read = temps_authz::AuthContext::new_api_key(
            user(),
            None,
            Some(vec![temps_authz::Permission::EnvironmentsRead]),
            "ci".into(),
            3,
        );
        let (status, body) = call(unset(), Some(without_read)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    #[tokio::test]
    async fn anyone_who_reads_deployments_is_told_what_is_wrong_and_where_to_fix_it() {
        let reader = temps_authz::AuthContext::new_session(user(), temps_authz::Role::Reader);
        let (status, body) = call(unset(), Some(reader)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "not_reachable");
        assert_eq!(body["cause"], "address");
        assert_eq!(body["api_url"], "http://localho.st/api");
        assert_eq!(body["setup_path"], "/settings");
        assert!(
            body["reason"]
                .as_str()
                .unwrap()
                .contains("No external URL is set"),
            "{body}"
        );
        assert!(
            body["fix"].as_str().unwrap().contains("external URL"),
            "{body}"
        );
        assert_eq!(body["alarm_id"], serde_json::Value::Null);
        assert_eq!(body["checked_at"], serde_json::Value::Null);

        let user_role = temps_authz::AuthContext::new_session(user(), temps_authz::Role::User);
        let (status, body) = call(
            Ok(("https://temps.example.com".to_string(), true)),
            Some(user_role),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["state"], "unknown");
        assert_eq!(body["cause"], serde_json::Value::Null);
        assert_eq!(body["fix"], serde_json::Value::Null);
    }

    #[tokio::test]
    async fn unreadable_settings_are_a_problem_response() {
        let admin = temps_authz::AuthContext::new_session(user(), temps_authz::Role::Admin);
        let (status, body) = call(Err("connection closed".to_string()), Some(admin)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body["title"], "Could not read the instance settings");
        assert_eq!(
            body["detail"],
            "Could not read the external URL of this Temps instance: connection closed"
        );
    }
}
