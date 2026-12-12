// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which parts of a sandbox's preview are reachable without a credential.
//!
//! `preview_access` gates the preview as a whole; these rules carve named
//! exceptions out of it, one rule per port:
//!
//! - a rule with `paths` makes only those paths public — an exact path
//!   (`/api/hook`) or a prefix (`/api/events/*`);
//! - a rule without `paths` makes the whole port public.
//!
//! Everything not named by a rule stays behind `preview_access` exactly as
//! before. The IP allow-list (`preview_allowed_cidrs`) is checked first and
//! still applies: a rule says "no credential needed", not "reachable from
//! anywhere".
//!
//! `GET` reports the rules together with each one's address, so a caller
//! configuring a provider needs one request rather than one per port.
//! `PUT` replaces the whole list; `POST` sets one port's rule and `DELETE`
//! removes it, both leaving the other ports alone.

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    response::IntoResponse,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use temps_auth::{permissions::Permission, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::{AuditContext, AuditOperation, RequestMetadata};
use temps_entities::ingress_mode::SandboxPreviewAccess;
use temps_workload::{PublicPortRule, SandboxPublicAccess};

use crate::handlers::preview_access::{audit_context, write_audit};
use crate::handlers::sandboxes::{sandbox_caller, sandbox_permission_guard};
use crate::handlers::SandboxAppState;
use crate::services::preview_urls::PreviewUrlParts;
use crate::services::sandbox_service::{PublicAccessChange, PublicAccessView};

/// Request body for `PUT /v1/sandboxes/{id}/public-access`: the complete
/// new rule list. Required, because the call replaces the whole setting —
/// an omitted member could never be read as "clear it". Send
/// `{"rules": []}` to make nothing public.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReplacePublicAccessBody {
    /// At most 20 rules, at most one per port. A rule's `paths` may hold at
    /// most 20 patterns of at most 256 characters; omit `paths` to make the
    /// whole port public.
    pub rules: Vec<PublicPortRule>,
}

/// Request body for `POST /v1/sandboxes/{id}/public-access`: one port's
/// rule, replacing that port's rule if it had one and leaving every other
/// port alone.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetPublicPortRuleBody {
    /// The port inside the sandbox, 1-65535. When the sandbox declared its
    /// ports, this must be one of them.
    #[schema(example = 3000)]
    pub port: u16,
    /// The public paths on that port. Omit (or send `null`) to make the
    /// whole port public; an empty list is refused, since it reads both
    /// ways.
    #[serde(default)]
    #[schema(example = json!(["/api/hook", "/api/events/*"]))]
    pub paths: Option<Vec<String>>,
}

/// One port's rule, with the address it applies to.
#[derive(Debug, Serialize, ToSchema)]
pub struct PublicAccessRuleResponse {
    /// The port inside the sandbox.
    pub port: u16,
    /// The public paths, or `null` when the whole port is public.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    /// Whether every path on this port is public.
    pub whole_port: bool,
    /// The port's preview address. Stable for the sandbox's whole life: it
    /// is derived from the sandbox's public id, so restarting, pausing and
    /// resuming never change it.
    pub url: String,
    /// The addresses this rule makes public. An exact path is a callable
    /// address as it stands; an entry whose last segment is a lone `*` (a
    /// prefix, or the whole port) is a pattern, so a caller replaces the
    /// `*` with the path it calls.
    pub public_urls: Vec<String>,
}

/// A sandbox's public-access rules.
#[derive(Debug, Serialize, ToSchema)]
pub struct PublicAccessResponse {
    /// Sandbox public id (`sbx_...`).
    pub id: String,
    /// The mode every path **not** named by a rule is still gated by.
    pub preview_access: SandboxPreviewAccess,
    /// Client networks allowed to open the preview URLs. Checked before the
    /// rules below, so it restricts public paths too. Empty = any address.
    pub preview_allowed_cidrs: Vec<String>,
    /// The ports the sandbox declared when it was created. A rule may only
    /// name one of these; empty means the sandbox declared none and any
    /// port is accepted.
    pub declared_ports: Vec<u16>,
    /// The rules, sorted by port. Empty = nothing is public.
    pub rules: Vec<PublicAccessRuleResponse>,
}

impl PublicAccessResponse {
    fn build(view: &PublicAccessView, parts: &PreviewUrlParts) -> Self {
        let sandbox = &view.sandbox;
        let rules = view
            .access()
            .rules
            .iter()
            .map(|rule| {
                let url = parts.url_for(&sandbox.public_id, rule.port);
                let public_urls = match rule.paths.as_ref() {
                    None => vec![format!("{url}/*")],
                    Some(paths) => paths.iter().map(|path| format!("{url}{path}")).collect(),
                };
                PublicAccessRuleResponse {
                    port: rule.port,
                    paths: rule.paths.clone(),
                    whole_port: rule.is_whole_port(),
                    url,
                    public_urls,
                }
            })
            .collect();
        Self {
            id: sandbox.public_id.clone(),
            preview_access: sandbox.preview_access,
            preview_allowed_cidrs: sandbox.preview_allowed_cidrs.clone(),
            declared_ports: view.declared_ports.clone(),
            rules,
        }
    }
}

/// Audit record for every change to a sandbox's public-access rules.
/// Carries the rules before and after, which is the whole point: these are
/// the only setting that lets an anonymous caller past the preview gate.
#[derive(Debug, Clone, Serialize)]
struct SandboxPublicAccessUpdatedAudit {
    context: AuditContext,
    sandbox_id: String,
    /// `replace` | `set_port` | `remove_port`.
    operation: &'static str,
    previous: SandboxPublicAccess,
    public_access: SandboxPublicAccess,
}

impl AuditOperation for SandboxPublicAccessUpdatedAudit {
    fn operation_type(&self) -> String {
        "SANDBOX_PUBLIC_ACCESS_UPDATED".to_string()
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
        serde_json::to_string(self).map_err(|source| {
            temps_core::AuditError::serialize(
                format!(
                    "SandboxPublicAccessUpdatedAudit for sandbox {}",
                    self.sandbox_id
                ),
                source,
            )
        })
    }
}

/// Everything the three write handlers do once the service has answered:
/// log, audit, and build the response.
async fn answer_change(
    state: &Arc<SandboxAppState>,
    metadata: &RequestMetadata,
    user_id: i32,
    operation: &'static str,
    change: PublicAccessChange,
) -> Result<Json<PublicAccessResponse>, Problem> {
    let current = change.view.access().clone();
    let public_id = change.view.sandbox.public_id.clone();
    tracing::info!(
        user_id = %user_id,
        sandbox_id = %public_id,
        operation,
        previous_rules = change.previous.rules.len(),
        rules = current.rules.len(),
        "sandbox public access updated"
    );
    let event = SandboxPublicAccessUpdatedAudit {
        context: audit_context(user_id, metadata),
        sandbox_id: public_id.clone(),
        operation,
        previous: change.previous,
        public_access: current,
    };
    write_audit(state, &event, &public_id).await;
    let parts = state.sandbox_service.preview_parts().await;
    Ok(Json(PublicAccessResponse::build(&change.view, &parts)))
}

/// Read which parts of the sandbox's preview need no credential, and the
/// address of each.
#[utoipa::path(
    tag = "Sandboxes",
    get,
    path = "/v1/sandboxes/{id}/public-access",
    operation_id = "sandbox_get_public_access",
    params(("id" = String, Path, description = "Sandbox public id (`sbx_...`)")),
    responses(
        (status = 200, description = "The sandbox's public-access rules", body = PublicAccessResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Sandbox not found"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn get_public_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, Problem> {
    sandbox_permission_guard(&auth, Permission::SandboxesRead, Permission::ProjectsRead)?;
    let view = state
        .sandbox_service
        .public_access(&id, sandbox_caller(&auth))
        .await?;
    let parts = state.sandbox_service.preview_parts().await;
    Ok(Json(PublicAccessResponse::build(&view, &parts)))
}

/// Replace every public-access rule.
///
/// The proxy applies the change within 30 seconds (its sandbox lookup
/// cache). `{"rules": []}` puts the whole preview back behind
/// `preview_access`.
#[utoipa::path(
    tag = "Sandboxes",
    put,
    path = "/v1/sandboxes/{id}/public-access",
    operation_id = "sandbox_replace_public_access",
    params(("id" = String, Path, description = "Sandbox public id (`sbx_...`)")),
    request_body = ReplacePublicAccessBody,
    responses(
        (status = 200, description = "Public access replaced", body = PublicAccessResponse),
        (status = 400, description = "An invalid rule: a port the sandbox does not declare, a path that is `/` or `/*`, a misplaced `*`, or more rules or paths than allowed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Sandbox not found"),
        (status = 409, description = "The sandbox is managed by an agent run"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn replace_public_access(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<String>,
    Json(body): Json<ReplacePublicAccessBody>,
) -> Result<impl IntoResponse, Problem> {
    sandbox_permission_guard(&auth, Permission::SandboxesWrite, Permission::ProjectsWrite)?;
    let user_id = auth.user_id();
    let change = state
        .sandbox_service
        .set_public_access(
            &id,
            sandbox_caller(&auth),
            SandboxPublicAccess { rules: body.rules },
        )
        .await?;
    answer_change(&state, &metadata, user_id, "replace", change).await
}

/// Make one port — or named paths on it — public, leaving the other ports
/// alone. Replaces that port's rule when it already had one.
#[utoipa::path(
    tag = "Sandboxes",
    post,
    path = "/v1/sandboxes/{id}/public-access",
    operation_id = "sandbox_set_public_port_rule",
    params(("id" = String, Path, description = "Sandbox public id (`sbx_...`)")),
    request_body = SetPublicPortRuleBody,
    responses(
        (status = 200, description = "The port's rule was set", body = PublicAccessResponse),
        (status = 400, description = "An invalid rule: a port the sandbox does not declare, a path that is `/` or `/*`, a misplaced `*`, or more rules or paths than allowed"),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Sandbox not found"),
        (status = 409, description = "The sandbox is managed by an agent run"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn set_public_port_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path(id): Path<String>,
    Json(body): Json<SetPublicPortRuleBody>,
) -> Result<impl IntoResponse, Problem> {
    sandbox_permission_guard(&auth, Permission::SandboxesWrite, Permission::ProjectsWrite)?;
    let user_id = auth.user_id();
    let change = state
        .sandbox_service
        .set_public_port_rule(
            &id,
            sandbox_caller(&auth),
            PublicPortRule {
                port: body.port,
                paths: body.paths,
            },
        )
        .await?;
    answer_change(&state, &metadata, user_id, "set_port", change).await
}

/// Remove one port's rule, putting that port back behind
/// `preview_access`.
#[utoipa::path(
    tag = "Sandboxes",
    delete,
    path = "/v1/sandboxes/{id}/public-access/{port}",
    operation_id = "sandbox_remove_public_port_rule",
    params(
        ("id" = String, Path, description = "Sandbox public id (`sbx_...`)"),
        ("port" = u16, Path, description = "The port whose rule to remove"),
    ),
    responses(
        (status = 200, description = "The port's rule was removed", body = PublicAccessResponse),
        (status = 401, description = "Unauthorized"),
        (status = 403, description = "Insufficient permissions"),
        (status = 404, description = "Sandbox not found, or it has no rule for that port"),
        (status = 409, description = "The sandbox is managed by an agent run"),
        (status = 500, description = "Internal server error")
    ),
    security(("bearer_auth" = []))
)]
pub async fn remove_public_port_rule(
    RequireAuth(auth): RequireAuth,
    State(state): State<Arc<SandboxAppState>>,
    Extension(metadata): Extension<RequestMetadata>,
    Path((id, port)): Path<(String, u16)>,
) -> Result<impl IntoResponse, Problem> {
    sandbox_permission_guard(&auth, Permission::SandboxesWrite, Permission::ProjectsWrite)?;
    let user_id = auth.user_id();
    let change = state
        .sandbox_service
        .remove_public_port_rule(&id, sandbox_caller(&auth), port)
        .await?;
    answer_change(&state, &metadata, user_id, "remove_port", change).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::StatusCode;
    use chrono::Utc;
    use std::sync::Mutex;
    use temps_auth::context::AuthContext;
    use temps_auth::permissions::Role;
    use temps_core::{
        AuditLogger, SensitiveAction, SensitiveActionAuthorizationError, SensitiveActionAuthorizer,
        SensitiveActionDecision, SensitiveActionPrincipal,
    };
    use temps_entities::{sandboxes, users};
    use tower::ServiceExt;

    const SANDBOX: &str = "sbx_deadbeef01234567";

    fn user() -> users::Model {
        let now = Utc::now();
        users::Model {
            id: 1,
            name: "Sandbox Owner".to_string(),
            email: "owner@example.com".to_string(),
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
        }
    }

    /// A `password` sandbox owned by `user_id`, declaring ports 3000 and
    /// 8080, with `rules` already public.
    fn row(user_id: i32, rules: Vec<PublicPortRule>) -> sandboxes::Model {
        let now = Utc::now();
        sandboxes::Model {
            id: 7,
            public_id: SANDBOX.into(),
            user_id: Some(user_id),
            agent_run_id: None,
            name: "sbx-7".into(),
            status: "running".into(),
            lifecycle: "ephemeral".into(),
            project_id: None,
            source_repo_url: None,
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 600,
            metadata: Some(serde_json::json!({"ports": [3000, 8080]})),
            backend: None,
            node_id: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: Some("$argon2id$hash".into()),
            preview_password_hint: Some("1234".into()),
            preview_access: SandboxPreviewAccess::Password,
            preview_allowed_cidrs: Vec::new(),
            public_access: sandboxes::StoredPublicAccess(
                SandboxPublicAccess { rules }
                    .normalized(&[])
                    .expect("valid fixture rules"),
            ),
            egress_policy: Default::default(),
            egress_recording: false,
        }
    }

    struct Allow;

    #[async_trait::async_trait]
    impl SensitiveActionAuthorizer for Allow {
        async fn authorize(
            &self,
            _action: &SensitiveAction,
            _principal: &SensitiveActionPrincipal,
        ) -> Result<SensitiveActionDecision, SensitiveActionAuthorizationError> {
            Ok(SensitiveActionDecision::Allow)
        }
    }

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
                .map_err(|_| {
                    temps_core::AuditError::write(
                        operation.operation_type(),
                        "audit mutex poisoned",
                    )
                })?
                .push((operation.operation_type(), operation.serialize()?));
            Ok(())
        }
    }

    fn metadata() -> RequestMetadata {
        RequestMetadata {
            ip_address: "198.51.100.4".into(),
            user_agent: "test".into(),
            headers: axum::http::HeaderMap::new(),
            visitor_id_cookie: None,
            session_id_cookie: None,
            base_url: "http://localhost".into(),
            scheme: "http".into(),
            host: "localhost".into(),
            is_secure: false,
        }
    }

    /// The sandbox routes over a mock database answering `results` in
    /// order. `role: None` sends the request without an auth context.
    fn app(
        role: Option<Role>,
        results: Vec<Vec<sandboxes::Model>>,
        audit: Arc<RecordingAudit>,
    ) -> axum::Router {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results(results)
                .into_connection(),
        );
        let service =
            Arc::new(crate::services::sandbox_service::tests::preview_test_service_with_db(db));
        let image_preparation =
            crate::services::sandbox_service::tests::image_preparation_for(&service);
        let state = Arc::new(SandboxAppState {
            sandbox_service: service,
            snapshot_service: None,
            project_access_checker: None,
            audit_service: Some(audit),
            sensitive_action_authorizer: Arc::new(Allow),
            image_preparation,
        });
        let router = crate::handlers::configure_routes()
            .with_state(state)
            .layer(Extension(metadata()));
        match role {
            Some(role) => router.layer(Extension(AuthContext::new_persisted_session(
                user(),
                role,
                9,
            ))),
            None => router,
        }
    }

    async fn send(
        app: axum::Router,
        method: &str,
        uri: &str,
        body: Option<&str>,
    ) -> (StatusCode, String) {
        let builder = axum::http::Request::builder().method(method).uri(uri);
        let request = match body {
            Some(body) => builder
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string())),
            None => builder.body(axum::body::Body::empty()),
        }
        .expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .expect("body");
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    const PUT_URI: &str = "/v1/sandboxes/sbx_deadbeef01234567/public-access";
    const ONE_PATH: &str = r#"{"rules":[{"port":3000,"paths":["/api/hook"]}]}"#;

    #[tokio::test]
    async fn every_route_refuses_an_unauthenticated_request() {
        for (method, uri, body) in [
            ("GET", PUT_URI, None),
            ("PUT", PUT_URI, Some(ONE_PATH)),
            ("POST", PUT_URI, Some(r#"{"port":8080}"#)),
            (
                "DELETE",
                "/v1/sandboxes/sbx_deadbeef01234567/public-access/3000",
                None,
            ),
        ] {
            let audit = Arc::new(RecordingAudit::default());
            let (status, _) = send(app(None, Vec::new(), audit), method, uri, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[tokio::test]
    async fn a_reader_may_read_the_rules_but_not_change_them() {
        for (method, uri, body) in [
            ("PUT", PUT_URI, Some(ONE_PATH)),
            ("POST", PUT_URI, Some(r#"{"port":8080}"#)),
            (
                "DELETE",
                "/v1/sandboxes/sbx_deadbeef01234567/public-access/3000",
                None,
            ),
        ] {
            let audit = Arc::new(RecordingAudit::default());
            let (status, text) = send(
                app(Some(Role::Reader), Vec::new(), audit),
                method,
                uri,
                body,
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method}: {text}");
            assert!(text.contains("sandboxes:write"), "{method}: {text}");
        }
        // Reading needs only the read permission.
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(Some(Role::Reader), vec![vec![row(1, Vec::new())]], audit),
            "GET",
            PUT_URI,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
    }

    #[tokio::test]
    async fn another_users_sandbox_is_not_found() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(
                Some(Role::User),
                vec![vec![row(2, Vec::new())]],
                audit.clone(),
            ),
            "PUT",
            PUT_URI,
            Some(ONE_PATH),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        assert!(text.contains(SANDBOX), "{text}");
        assert!(audit.records.lock().expect("audit").is_empty());
    }

    #[tokio::test]
    async fn get_reports_each_rule_with_the_address_it_applies_to() {
        let existing = vec![
            PublicPortRule::paths(3000, &["/api/hook", "/api/events/*"]),
            PublicPortRule::whole_port(8080),
        ];
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(Some(Role::User), vec![vec![row(1, existing)]], audit),
            "GET",
            PUT_URI,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(json["id"], SANDBOX);
        assert_eq!(json["preview_access"], "password");
        assert_eq!(json["declared_ports"], serde_json::json!([3000, 8080]));

        let first = &json["rules"][0];
        assert_eq!(first["port"], 3000);
        assert_eq!(first["whole_port"], false);
        assert_eq!(
            first["paths"],
            serde_json::json!(["/api/hook", "/api/events/*"])
        );
        // The address is the port's stable preview host, and every public
        // URL is spelled out so a caller can paste one straight into
        // whatever will call it.
        let url = first["url"].as_str().expect("url");
        assert!(url.contains("ws-deadbeef01234567-3000"), "{url}");
        assert_eq!(
            first["public_urls"],
            serde_json::json!([format!("{url}/api/hook"), format!("{url}/api/events/*")])
        );

        let second = &json["rules"][1];
        assert_eq!(second["port"], 8080);
        assert_eq!(second["whole_port"], true);
        assert!(second.get("paths").is_none(), "{second}");
        let url = second["url"].as_str().expect("url");
        assert!(url.contains("ws-deadbeef01234567-8080"), "{url}");
        assert_eq!(
            second["public_urls"],
            serde_json::json!([format!("{url}/*")])
        );
    }

    #[tokio::test]
    async fn invalid_rules_are_refused_with_the_offending_value() {
        for (body, needle) in [
            // `/` and `/*` would open the whole port.
            (r#"{"rules":[{"port":3000,"paths":["/"]}]}"#, "omit 'paths'"),
            (
                r#"{"rules":[{"port":3000,"paths":["/*"]}]}"#,
                "omit 'paths'",
            ),
            // A wildcard anywhere but the last segment.
            (
                r#"{"rules":[{"port":3000,"paths":["/api/*/hook"]}]}"#,
                "last segment",
            ),
            // A `..` segment, which normalisation would resolve away.
            (
                r#"{"rules":[{"port":3000,"paths":["/api/../hook"]}]}"#,
                "'..' segment",
            ),
            // An empty list reads both ways, so it is refused.
            (r#"{"rules":[{"port":3000,"paths":[]}]}"#, "omit 'paths'"),
            // Port 0 is not a port.
            (r#"{"rules":[{"port":0}]}"#, "port 0 is not a port"),
            // One rule per port.
            (
                r#"{"rules":[{"port":3000},{"port":3000,"paths":["/api/hook"]}]}"#,
                "more than one rule",
            ),
        ] {
            let audit = Arc::new(RecordingAudit::default());
            let (status, text) = send(
                app(
                    Some(Role::User),
                    vec![vec![row(1, Vec::new())], vec![row(1, Vec::new())]],
                    audit.clone(),
                ),
                "PUT",
                PUT_URI,
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {text}");
            assert!(text.contains(needle), "{body}: {text}");
            assert!(
                audit.records.lock().expect("audit").is_empty(),
                "{body} must not be audited"
            );
        }
    }

    #[tokio::test]
    async fn a_port_the_sandbox_does_not_declare_is_refused_and_names_the_declared_ones() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(
                Some(Role::User),
                vec![vec![row(1, Vec::new())], vec![row(1, Vec::new())]],
                audit,
            ),
            "POST",
            PUT_URI,
            Some(r#"{"port":9999}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(text.contains("9999"), "{text}");
        assert!(text.contains("3000, 8080"), "{text}");
    }

    #[tokio::test]
    async fn an_unknown_field_is_refused_rather_than_silently_ignored() {
        let audit = Arc::new(RecordingAudit::default());
        let (status, _) = send(
            app(Some(Role::User), Vec::new(), audit),
            "PUT",
            PUT_URI,
            Some(r#"{"rules":[{"port":3000,"path":["/api/hook"]}]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn deleting_a_rule_the_sandbox_does_not_have_is_not_found() {
        let existing = vec![PublicPortRule::whole_port(8080)];
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(
                Some(Role::User),
                vec![vec![row(1, existing.clone())], vec![row(1, existing)]],
                audit.clone(),
            ),
            "DELETE",
            "/v1/sandboxes/sbx_deadbeef01234567/public-access/3000",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{text}");
        // The message says which ports do have rules, so the caller can see
        // what it meant to address.
        assert!(text.contains("port 3000"), "{text}");
        assert!(text.contains("8080"), "{text}");
        assert!(audit.records.lock().expect("audit").is_empty());
    }

    #[tokio::test]
    async fn the_owner_replaces_the_rules_and_it_is_audited() {
        let updated = row(1, vec![PublicPortRule::paths(3000, &["/api/hook"])]);
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(
                Some(Role::User),
                vec![
                    // find_accessible, then the locked read, then the write.
                    vec![row(1, Vec::new())],
                    vec![row(1, Vec::new())],
                    vec![updated],
                ],
                audit.clone(),
            ),
            "PUT",
            PUT_URI,
            Some(ONE_PATH),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(json["rules"][0]["port"], 3000);
        assert_eq!(json["rules"][0]["paths"], serde_json::json!(["/api/hook"]));

        let records = audit.records.lock().expect("audit");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].0, "SANDBOX_PUBLIC_ACCESS_UPDATED");
        // The record carries both sides: these rules are the only setting
        // that lets an anonymous caller past the gate.
        assert!(
            records[0].1.contains("\"operation\":\"replace\""),
            "{}",
            records[0].1
        );
        assert!(
            records[0].1.contains("\"previous\":{\"rules\":[]}"),
            "{}",
            records[0].1
        );
        assert!(records[0].1.contains("/api/hook"), "{}", records[0].1);
        assert!(records[0].1.contains(SANDBOX), "{}", records[0].1);
    }

    #[tokio::test]
    async fn clearing_every_rule_is_a_write_that_is_audited_too() {
        let existing = vec![PublicPortRule::whole_port(8080)];
        let cleared = row(1, Vec::new());
        let audit = Arc::new(RecordingAudit::default());
        let (status, text) = send(
            app(
                Some(Role::User),
                vec![
                    vec![row(1, existing.clone())],
                    vec![row(1, existing)],
                    vec![cleared],
                ],
                audit.clone(),
            ),
            "PUT",
            PUT_URI,
            Some(r#"{"rules":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let json: serde_json::Value = serde_json::from_str(&text).expect("json");
        assert_eq!(json["rules"], serde_json::json!([]));
        let records = audit.records.lock().expect("audit");
        assert_eq!(records.len(), 1);
        assert!(
            records[0].1.contains("\"public_access\":{\"rules\":[]}"),
            "{}",
            records[0].1
        );
    }

    #[test]
    fn the_routes_and_schemas_are_in_the_openapi_document() {
        use utoipa::OpenApi;
        let api = crate::handlers::SandboxApiDoc::openapi();
        let get_put_post = api
            .paths
            .paths
            .get("/v1/sandboxes/{id}/public-access")
            .expect("public-access path");
        assert!(get_put_post.get.is_some(), "GET missing");
        assert!(get_put_post.put.is_some(), "PUT missing");
        assert!(get_put_post.post.is_some(), "POST missing");
        let per_port = api
            .paths
            .paths
            .get("/v1/sandboxes/{id}/public-access/{port}")
            .expect("per-port path");
        assert!(per_port.delete.is_some(), "DELETE missing");

        let schemas = &api.components.as_ref().expect("components").schemas;
        for name in [
            "ReplacePublicAccessBody",
            "SetPublicPortRuleBody",
            "PublicAccessResponse",
            "PublicAccessRuleResponse",
            "PublicPortRule",
        ] {
            assert!(schemas.contains_key(name), "{name} missing");
        }
    }

    #[test]
    fn the_audit_record_names_the_operation_and_both_sides() {
        let previous = SandboxPublicAccess::default();
        let public_access = SandboxPublicAccess {
            rules: vec![PublicPortRule::paths(3000, &["/api/hook"])],
        };
        let event = SandboxPublicAccessUpdatedAudit {
            context: audit_context(1, &metadata()),
            sandbox_id: SANDBOX.to_string(),
            operation: "set_port",
            previous,
            public_access,
        };
        assert_eq!(event.operation_type(), "SANDBOX_PUBLIC_ACCESS_UPDATED");
        let json = AuditOperation::serialize(&event).expect("serialize");
        assert!(json.contains("\"operation\":\"set_port\""), "{json}");
        assert!(json.contains("\"previous\":{\"rules\":[]}"), "{json}");
        assert!(json.contains("/api/hook"), "{json}");
        assert!(json.contains(SANDBOX), "{json}");
    }
}
