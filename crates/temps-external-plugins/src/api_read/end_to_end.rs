// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A plugin reads vulnerability scans through the real pieces: the channel's
//! dispatcher, the platform router, the scan handlers and a real database.

use std::sync::Arc;
use std::time::SystemTime;

use axum::extract::{Path, State};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use sea_orm::{ActiveModelTrait, ConnectionTrait, DatabaseBackend, Set, Statement};
use temps_auth::permissions::Permission;
use temps_auth::{never_for_plugins, permission_check, permission_guard, RequireAuth};
use temps_core::problemdetails::Problem;
use temps_core::ProjectAccessChecker;
use temps_plugin_protocol::channel::{
    ActorToken, ApiCall, CallOutcome, ChannelError, ChannelErrorCode, ChannelRequest, DenialReason,
    GetDeployment, GetEnvironment, GetHostCapabilities, GetLastDeployment, GetProject, HttpMethod,
    JsonBody, ListDeployments, ListEnvironments, ListProjects, PlatformCallRequest,
    PlatformCallResponse, PluginHostPermission,
};
use temps_plugin_protocol::{ApiPermissionRequest, PluginCapability};
use temps_vulnerability_scanner::{
    TrivyScanner, VulnerabilityScanService, VulnerabilityScannerAppState,
};

use crate::actor::{encode_plugin_actor_token, ActorPrincipal, PLUGIN_ACTOR_TOKEN_TTL};
use crate::channel::tests::RecordedAudit;
use crate::channel::{dispatch_request, HostApiBridge, HostApiSlot, RequestedAccess};
use crate::grants::{PluginGrantConfig, PluginGrantService, PluginPermissionScope};
use crate::host_api::RouterHostApi;
use crate::manager::services::tests::{platform, Platform};

const PLUGIN: &str = "reports";
const SCANS: &str = "vulnerability_scans:read";
const ADMIN: i32 = 7;
const MEMBER: i32 = 8;

/// A service with a deployment that was scanned.
#[derive(Debug, Clone, Copy)]
struct Scanned {
    project: i32,
    environment: i32,
    deployment: i32,
    scan: i32,
}

/// Lets [`MEMBER`] see one project.
struct OnlyProject(i32);

#[async_trait::async_trait]
impl ProjectAccessChecker for OnlyProject {
    async fn user_can_access_project(
        &self,
        _user_id: i32,
        project_id: i32,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        Ok(project_id == self.0)
    }
}

/// Would let any action through, so only a missing person can refuse it.
struct AlwaysConfirmed;

#[async_trait::async_trait]
impl temps_core::SensitiveActionAuthorizer for AlwaysConfirmed {
    async fn authorize(
        &self,
        _action: &temps_core::SensitiveAction,
        _principal: &temps_core::SensitiveActionPrincipal,
    ) -> Result<temps_core::SensitiveActionDecision, temps_core::SensitiveActionAuthorizationError>
    {
        Ok(temps_core::SensitiveActionDecision::Allow)
    }
}

struct World {
    platform: Platform,
    a: Scanned,
    b: Scanned,
    bridge: Arc<dyn HostApiBridge>,
    crypto: Arc<temps_core::CookieCrypto>,
    grants: PluginGrantService,
    actor_id: String,
    audit: Arc<RecordedAudit>,
    requested: RequestedAccess,
}

async fn row_id(platform: &Platform, sql: &str, values: Vec<sea_orm::Value>) -> i32 {
    platform
        .db()
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect(sql)
        .expect("one row")
        .try_get("", "id")
        .expect("id")
}

async fn scanned(platform: &Platform, name: &str) -> Scanned {
    let binding = platform.service(name).await;
    let deployment = platform.deploy(binding, 9).await;
    let scan = row_id(
        platform,
        "INSERT INTO vulnerability_scans (project_id, environment_id, deployment_id, \
             scanner_type, status, total_count, critical_count, high_count, medium_count, \
             low_count, unknown_count, started_at, created_at, updated_at) \
         VALUES ($1, $2, $3, 'trivy', 'completed', 1, 1, 0, 0, 0, 0, NOW(), NOW(), NOW()) \
         RETURNING id",
        vec![
            binding.project_id.into(),
            binding.environment_id.into(),
            deployment.into(),
        ],
    )
    .await;
    row_id(
        platform,
        "INSERT INTO vulnerabilities (scan_id, vulnerability_id, package_name, \
             installed_version, severity, title, created_at) \
         VALUES ($1, $2, 'example-package', '1.0.0', 'CRITICAL', 'Synthetic finding', NOW()) \
         RETURNING id",
        vec![scan.into(), format!("CVE-0000-{scan}").into()],
    )
    .await;
    Scanned {
        project: binding.project_id,
        environment: binding.environment_id,
        deployment,
        scan,
    }
}

/// Endpoints with the shapes the platform has besides the scan handlers.
fn other_routes() -> Router {
    /// Answers for every project at once.
    async fn across_projects(RequireAuth(auth): RequireAuth) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        Ok(Json(vec!["every project"]))
    }
    /// Lists two projects, filtered by the grant as `GET /projects` is.
    async fn filtered(
        RequireAuth(auth): RequireAuth,
        Path((first, second)): Path<(i32, i32)>,
    ) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        let only = auth.delegated_project_filter(&Permission::VulnerabilityScansRead);
        let listed: Vec<i32> = [first, second]
            .into_iter()
            .filter(|id| only.as_ref().is_none_or(|only| only.contains(id)))
            .collect();
        auth.record_delegated_listing(listed.iter().copied());
        Ok(Json(listed))
    }
    /// Checks who is calling and nothing else.
    async fn unguarded(RequireAuth(_auth): RequireAuth) -> impl IntoResponse {
        Json("unguarded")
    }
    /// Says it found nothing, with a detail nobody showed to be allowed.
    async fn missing(RequireAuth(_auth): RequireAuth) -> impl IntoResponse {
        (axum::http::StatusCode::NOT_FOUND, Json("private detail"))
    }
    async fn needs(
        RequireAuth(auth): RequireAuth,
        Path(name): Path<String>,
    ) -> Result<impl IntoResponse, Problem> {
        let permission = Permission::from_str(&name).expect("a permission");
        permission_check!(auth, permission);
        Ok(Json("read"))
    }
    async fn credential(RequireAuth(auth): RequireAuth) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        Ok((
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json("credential"),
        ))
    }
    async fn credential_error(
        RequireAuth(auth): RequireAuth,
    ) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        Ok((
            axum::http::StatusCode::CONFLICT,
            [(axum::http::header::CACHE_CONTROL, "no-store")],
            Json("credential"),
        ))
    }
    async fn broken(RequireAuth(auth): RequireAuth) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        Ok((
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json("broken"),
        ))
    }
    async fn stream(RequireAuth(auth): RequireAuth) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        Ok((
            [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
            "data: one\n\n",
        ))
    }
    async fn confirmed(
        RequireAuth(auth): RequireAuth,
        State(authorizer): State<Arc<dyn temps_core::SensitiveActionAuthorizer>>,
    ) -> Result<impl IntoResponse, Problem> {
        permission_guard!(auth, VulnerabilityScansRead);
        temps_auth::require_sensitive_action(
            authorizer.as_ref(),
            &auth,
            temps_core::SensitiveAction::ChangeExternalPluginGrants {
                name: PLUGIN.to_string(),
            },
        )
        .await?;
        Ok(Json("confirmed"))
    }

    let authorizer: Arc<dyn temps_core::SensitiveActionAuthorizer> = Arc::new(AlwaysConfirmed);
    Router::new()
        .route("/all-scans", get(across_projects))
        .route("/filtered/{first}/{second}", get(filtered))
        .route("/unguarded", get(unguarded))
        .route("/missing", get(missing))
        .route("/needs/{permission}", get(needs))
        .route("/credential", get(credential))
        .route("/credential-error", get(credential_error))
        .route("/broken", get(broken))
        .route("/stream", get(stream))
        .route("/confirmed", get(confirmed).with_state(authorizer))
        .merge(never_for_plugins(
            Router::new().route("/auth/sessions", get(across_projects)),
            "Sign-in, sessions and accounts",
        ))
}

async fn world(reason: &str) -> Option<World> {
    let platform = platform(reason).await?;
    let a = scanned(&platform, "service-a").await;
    let b = scanned(&platform, "service-b").await;

    let db = platform.db();
    let crypto = Arc::new(
        temps_core::CookieCrypto::new("plugin-read-end-to-end-test-0001").expect("test key"),
    );
    let users = Arc::new(temps_auth::UserService::new(
        db.clone(),
        Arc::new(temps_core::EncryptionService::new(&"7a".repeat(32)).expect("test key")),
    ));
    let audit = Arc::new(RecordedAudit::default());
    let state = Arc::new(VulnerabilityScannerAppState {
        scan_service: Arc::new(VulnerabilityScanService::new(
            db.clone(),
            Arc::new(TrivyScanner::new(Arc::new(
                temps_core::DockerHandle::disabled(
                    temps_core::PROFILE_CONTROL_PLANE,
                    "nothing is scanned here",
                ),
            ))),
        )),
        audit_service: audit.clone(),
        db: db.clone(),
        telemetry: Arc::new(temps_core::NoopTelemetryReporter),
        project_access_checker: Some(Arc::new(OnlyProject(a.project))),
    });
    let router = Router::new().nest(
        "/api",
        temps_vulnerability_scanner::handlers::configure_routes()
            .with_state(state)
            .merge(other_routes()),
    );

    for user in [ADMIN, MEMBER] {
        platform.user(user).await;
        temps_entities::sessions::ActiveModel {
            id: Set(user),
            user_id: Set(user),
            session_token: Set(format!("session-{user}")),
            expires_at: Set(chrono::Utc::now() + chrono::Duration::hours(1)),
            mfa_pending: Set(false),
            mfa_failed_attempts: Set(0),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("session");
    }
    db.execute_unprepared(&format!(
        "INSERT INTO roles (name, created_at, updated_at) VALUES ('admin', NOW(), NOW()) \
             ON CONFLICT DO NOTHING; \
         INSERT INTO user_roles (user_id, role_id, created_at, updated_at) \
             SELECT {ADMIN}, id, NOW(), NOW() FROM roles WHERE name = 'admin' LIMIT 1;"
    ))
    .await
    .expect("administrator");

    let grants = PluginGrantService::new(db.clone());
    let actor_id = grants
        .ensure_actor(PLUGIN, "sha256:test", "service:reports")
        .await
        .expect("plugin actor")
        .actor
        .id;
    Some(World {
        a,
        b,
        bridge: Arc::new(RouterHostApi::new(
            router,
            db.clone(),
            crypto.clone(),
            users,
        )),
        crypto,
        grants,
        actor_id,
        audit,
        requested: RequestedAccess {
            capabilities: Vec::new(),
            host_permissions: Vec::new(),
            api_permissions: vec![ApiPermissionRequest {
                permission: SCANS.to_string(),
                reason: "Lists open findings".to_string(),
            }],
        },
        platform,
    })
}

fn scope(permission: &str, project_ids: Option<Vec<i32>>) -> PluginPermissionScope {
    PluginPermissionScope {
        permission: permission.to_string(),
        project_ids,
    }
}

impl World {
    async fn grant(&self, api_permissions: Vec<PluginPermissionScope>) {
        self.grants
            .update(
                PLUGIN,
                PluginGrantConfig {
                    api_permissions: Some(api_permissions),
                    ..Default::default()
                },
            )
            .await
            .expect("grant");
    }

    async fn send(&self, call: PlatformCallRequest) -> Result<PlatformCallResponse, ChannelError> {
        let host_api: HostApiSlot = tokio::sync::RwLock::new(Some(self.bridge.clone()));
        let auditor: Arc<dyn temps_core::AuditLogger> = self.audit.clone();
        let response = dispatch_request(
            PLUGIN,
            self.platform.db().as_ref(),
            &host_api,
            &self.requested,
            &[],
            &tokio::sync::Notify::new(),
            &self.grants,
            &self.actor_id,
            "sha256:test",
            &tokio::sync::RwLock::new(None),
            &tokio::sync::RwLock::new(Some(auditor)),
            &ChannelRequest { id: 1, call },
        )
        .await;
        match response.outcome {
            CallOutcome::Ok(answer) => Ok(*answer),
            CallOutcome::Err(error) => Err(error),
        }
    }

    async fn read_as(
        &self,
        user: i32,
        principal: ActorPrincipal,
        path: &str,
    ) -> Result<(u16, serde_json::Value), ChannelError> {
        let (token, _) = encode_plugin_actor_token(
            &self.crypto,
            PLUGIN,
            user,
            principal,
            PLUGIN_ACTOR_TOKEN_TTL,
            SystemTime::now(),
        )
        .expect("actor token");
        let call = ApiCall {
            method: HttpMethod::Get,
            path: path.to_string(),
            query: None,
            body: None,
            actor: ActorToken::new(token),
        };
        match self.send(PlatformCallRequest::ApiCall(call)).await? {
            PlatformCallResponse::ApiCall(answer) => Ok((
                answer.status,
                serde_json::from_str(answer.body.as_str()).expect("JSON answer"),
            )),
            other => panic!("unexpected answer {other:?}"),
        }
    }

    /// Read as a signed-in user.
    async fn read(&self, user: i32, path: &str) -> Result<(u16, serde_json::Value), ChannelError> {
        self.read_as(user, ActorPrincipal::Session { session_id: user }, path)
            .await
    }

    /// Read as a signed-in user, who gets the data itself: a withheld
    /// answer, also a 404, is not one.
    async fn ok(&self, user: i32, path: &str) -> serde_json::Value {
        match self.read(user, path).await {
            Ok((200, body)) => body,
            other => panic!("{path} was not answered with its data: {other:?}"),
        }
    }

    async fn refused(&self, user: i32, path: &str) -> DenialReason {
        let error = match self.read(user, path).await {
            Err(error) => error,
            Ok(answer) => panic!("{path} was answered: {answer:?}"),
        };
        assert_eq!(error.code, ChannelErrorCode::PermissionDenied, "{error}");
        error.reason.unwrap_or_else(|| panic!("no reason: {error}"))
    }

    /// Every way there is to read the scans of one project.
    fn paths_of(&self, of: Scanned) -> Vec<String> {
        vec![
            format!("/projects/{}/vulnerability-scans", of.project),
            format!("/projects/{}/vulnerability-scans/latest", of.project),
            format!("/projects/{}/vulnerability-scans/environments", of.project),
            format!("/deployments/{}/vulnerability-scan", of.deployment),
            format!("/vulnerability-scans/{}", of.scan),
            format!("/vulnerability-scans/{}/vulnerabilities", of.scan),
        ]
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_granted_one_project_reads_its_scans_and_no_other() {
    let Some(world) = world("a plugin reading scans").await else {
        return;
    };
    world
        .grant(vec![scope(SCANS, Some(vec![world.a.project]))])
        .await;

    for path in world.paths_of(world.a) {
        let (status, body) = world
            .read(ADMIN, &path)
            .await
            .unwrap_or_else(|error| panic!("{path}: {error}"));
        assert_eq!(status, 200, "{path}: {body}");
        // Nothing of the other project is in any answer.
        let text = body.to_string();
        assert!(
            !text.contains(&format!("CVE-0000-{}", world.b.scan)),
            "{path}: {text}"
        );
    }
    let (_, scans) = world
        .read(
            ADMIN,
            &format!("/projects/{}/vulnerability-scans", world.a.project),
        )
        .await
        .expect("scans of A");
    let listed = scans["data"].as_array().expect("a list");
    assert_eq!(listed.len(), 1, "{scans}");
    assert_eq!(scans["total"], 1);
    assert_eq!(listed[0]["id"], world.a.scan);
    let (_, findings) = world
        .read(
            ADMIN,
            &format!("/vulnerability-scans/{}/vulnerabilities", world.a.scan),
        )
        .await
        .expect("findings of A");
    assert!(
        findings
            .to_string()
            .contains(&format!("CVE-0000-{}", world.a.scan)),
        "{findings}"
    );

    for path in world.paths_of(world.b) {
        assert_eq!(
            world.refused(ADMIN, &path).await,
            DenialReason::NotGrantedForProject,
            "{path}"
        );
    }
    // A list across projects is not answered at all, so it cannot reveal B.
    assert_eq!(
        world.refused(ADMIN, "/all-scans").await,
        DenialReason::NotGrantedForProject
    );
    // A record that does not exist is not a refusal, and says nothing.
    let (status, body) = world
        .read(ADMIN, "/vulnerability-scans/999999")
        .await
        .expect("missing scan");
    assert_eq!(status, 404);
    assert_eq!(body["title"], "Withheld From This Plugin");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_step_that_is_missing_is_named_and_a_change_applies_to_the_next_call() {
    let Some(world) = world("refusing a plugin's reads").await else {
        return;
    };
    let of_a = format!("/projects/{}/vulnerability-scans", world.a.project);
    let of_b = format!("/projects/{}/vulnerability-scans", world.b.project);

    // Requested, and granted nothing.
    assert_eq!(world.refused(ADMIN, &of_a).await, DenialReason::NotGranted);
    // Granted for every project.
    world.grant(vec![scope(SCANS, None)]).await;
    world.ok(ADMIN, &of_a).await;
    world.ok(ADMIN, &of_b).await;
    world.ok(ADMIN, "/all-scans").await;
    // Moved from all to B, over the same channel.
    world
        .grant(vec![scope(SCANS, Some(vec![world.b.project]))])
        .await;
    assert_eq!(
        world.refused(ADMIN, &of_a).await,
        DenialReason::NotGrantedForProject
    );
    world.ok(ADMIN, &of_b).await;
    // Taken away.
    world.grant(Vec::new()).await;
    assert_eq!(world.refused(ADMIN, &of_b).await, DenialReason::NotGranted);
    // Not requested at all.
    world.grant(vec![scope(SCANS, None)]).await;
    assert_eq!(
        world.refused(ADMIN, "/needs/error_tracking:read").await,
        DenialReason::NotRequested
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_permission_the_manifest_does_not_request_is_refused_even_when_granted() {
    let Some(mut world) = world("a permission that is not requested").await else {
        return;
    };
    world.grant(vec![scope("error_tracking:read", None)]).await;
    let of_a = format!("/projects/{}/vulnerability-scans", world.a.project);
    world.requested.api_permissions = vec![ApiPermissionRequest {
        permission: "deployments:read".to_string(),
        reason: String::new(),
    }];
    assert_eq!(
        world.refused(ADMIN, &of_a).await,
        DenialReason::NotRequested
    );
    assert_eq!(
        world.refused(ADMIN, "/needs/error_tracking:read").await,
        DenialReason::NotRequested,
        "granted to an earlier version of the plugin"
    );
    // Asking for nothing refuses it before it is dispatched.
    world.requested.api_permissions = Vec::new();
    assert_eq!(
        world.refused(ADMIN, &of_a).await,
        DenialReason::NotRequested
    );
    // A name this Temps does not know breaks nothing and grants nothing.
    world.requested.api_permissions = vec![
        ApiPermissionRequest {
            permission: "time_travel:read".to_string(),
            reason: String::new(),
        },
        ApiPermissionRequest {
            permission: SCANS.to_string(),
            reason: String::new(),
        },
    ];
    world.grant(vec![scope(SCANS, None)]).await;
    world.ok(ADMIN, &of_a).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_plugin_reads_no_more_than_the_person_it_acts_for() {
    let Some(world) = world("a plugin acting for somebody").await else {
        return;
    };
    world.grant(vec![scope(SCANS, None)]).await;

    // The member has the permission and access to A only.
    for path in world.paths_of(world.a) {
        world.ok(MEMBER, &path).await;
    }
    for path in world.paths_of(world.b) {
        assert_eq!(
            world.refused(MEMBER, &path).await,
            DenialReason::CallerLacks,
            "{path}"
        );
    }

    // A key of the administrator's that may not read scans.
    let key = row_id(
        &world.platform,
        "INSERT INTO api_keys (name, key_hash, key_prefix, user_id, role_type, permissions, \
             is_active, created_at, updated_at) \
         VALUES ('limited', 'hash', 'tk_test', $1, 'custom', '[\"projects:read\"]', TRUE, \
             NOW(), NOW()) RETURNING id",
        vec![ADMIN.into()],
    )
    .await;
    let refused = world
        .read_as(
            ADMIN,
            ActorPrincipal::ApiKey {
                key_id: key,
                source: None,
            },
            &format!("/projects/{}/vulnerability-scans", world.a.project),
        )
        .await
        .expect_err("the key may not read scans");
    assert_eq!(refused.reason, Some(DenialReason::CallerLacks));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_areas_stay_out_of_reach_with_every_permission_granted() {
    let Some(mut world) = world("the areas no plugin may read").await else {
        return;
    };
    let grantable = |permission: &Permission| {
        matches!(
            permission.plugin_read_access(),
            temps_auth::PluginReadAccess::PerProject | temps_auth::PluginReadAccess::WholeInstance
        )
    };
    world.requested.api_permissions = Permission::all()
        .iter()
        .map(|permission| ApiPermissionRequest {
            permission: permission.to_string(),
            reason: String::new(),
        })
        .collect();
    world
        .grant(
            Permission::all()
                .iter()
                .filter(|permission| grantable(permission))
                .map(|permission| scope(&permission.to_string(), None))
                .collect(),
        )
        .await;

    for permission in Permission::all() {
        let path = format!("/needs/{permission}");
        match world.read(ADMIN, &path).await {
            Ok((status, _)) => {
                assert!(grantable(&permission), "{permission} was read");
                assert_eq!(status, 200, "{permission}");
            }
            Err(error) => {
                assert!(!grantable(&permission), "{permission}: {error}");
                assert_eq!(
                    error.reason,
                    Some(DenialReason::NeverDelegable),
                    "{permission}: {error}"
                );
            }
        }
    }
    for path in [
        // Routes of an area kept from plugins, whatever they check themselves.
        "/auth/sessions",
        // Nothing an administrator could have granted protects it.
        "/unguarded",
        // Marked by the platform as carrying a credential.
        "/credential",
        "/credential-error",
        // Needs a person to confirm.
        "/confirmed",
        // Other plugins, in any spelling.
        "/x/plugins",
        "/X/plugins",
        "/x/other-plugin/data",
        // Spellings of something else.
        "/all-scans/../auth/sessions",
        "/all-scans/%2e%2e/auth/sessions",
        "//auth/sessions",
        "/auth//sessions",
        "/auth/sessions/",
        "/AUTH/sessions",
        "/all-scans?x=/auth/sessions",
        "/all-scans#/auth/sessions",
    ] {
        assert_eq!(
            world.refused(ADMIN, path).await,
            DenialReason::NeverDelegable,
            "{path}"
        );
    }
    // A stream is not an answer.
    let streamed = world.read(ADMIN, "/stream").await.expect_err("a stream");
    assert_eq!(streamed.code, ChannelErrorCode::InvalidParams);
    // An error nothing vouched for keeps its status and loses its text.
    let (status, body) = world.read(ADMIN, "/missing").await.expect("missing");
    assert_eq!(status, 404);
    assert!(!body.to_string().contains("private detail"), "{body}");

    // A change is not a read, whatever is granted.
    let (token, _) = encode_plugin_actor_token(
        &world.crypto,
        PLUGIN,
        ADMIN,
        ActorPrincipal::Session { session_id: ADMIN },
        PLUGIN_ACTOR_TOKEN_TTL,
        SystemTime::now(),
    )
    .expect("actor token");
    for method in [
        HttpMethod::Post,
        HttpMethod::Put,
        HttpMethod::Patch,
        HttpMethod::Delete,
    ] {
        let refused = world
            .send(PlatformCallRequest::ApiCall(ApiCall {
                method,
                path: format!("/vulnerability-scans/{}", world.a.scan),
                query: None,
                body: Some(temps_plugin_protocol::channel::CallBody::Json(
                    JsonBody::from_raw("{}"),
                )),
                actor: ActorToken::new(token.clone()),
            }))
            .await
            .expect_err("a change");
        assert_eq!(refused.code, ChannelErrorCode::PermissionDenied);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reads_are_recorded_with_what_they_used_and_why_they_were_refused() {
    let Some(world) = world("recording a plugin's reads").await else {
        return;
    };
    world
        .grant(vec![scope(SCANS, Some(vec![world.a.project]))])
        .await;
    let of_a = format!("/vulnerability-scans/{}", world.a.scan);
    let of_b = format!("/vulnerability-scans/{}", world.b.scan);
    world.ok(ADMIN, &of_a).await;
    world.refused(ADMIN, &of_b).await;
    world.refused(ADMIN, "/x/plugins").await;

    let read = world.audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_SUCCEEDED");
    assert_eq!(read.len(), 1, "{read:?}");
    assert_eq!(
        read[0].1["api_read"],
        serde_json::json!({
            "method": "GET",
            "path": of_a,
            "acting_user_id": ADMIN,
            "permissions": [SCANS],
            "project_ids": [world.a.project],
        })
    );
    // A list filtered by the grant is recorded with what it returned.
    let filtered = format!("/filtered/{}/{}", world.a.project, world.b.project);
    assert_eq!(
        world.ok(ADMIN, &filtered).await,
        serde_json::json!([world.a.project])
    );
    let read = world.audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_SUCCEEDED");
    assert_eq!(read.len(), 2, "{read:?}");
    assert_eq!(
        read[1].1["api_read"]["project_ids"],
        serde_json::json!([world.a.project])
    );

    let denied = world.audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_DENIED");
    assert_eq!(denied.len(), 2, "{denied:?}");
    assert_eq!(denied[0].1["actor"]["name"], PLUGIN);
    assert_eq!(denied[0].1["api_read"]["path"], of_b);
    assert_eq!(denied[0].1["api_read"]["acting_user_id"], ADMIN);
    assert_eq!(denied[0].1["api_read"]["reason"], "not_granted_for_project");
    // Refused before it reached the platform.
    assert_eq!(denied[1].1["api_read"]["path"], "/x/plugins");
    assert_eq!(denied[1].1["api_read"]["reason"], "never_delegable");

    // What somebody searched for is not recorded, also when it was put where
    // a path belongs.
    for path in ["/all-scans?search=private", "/all-scans#private"] {
        world.refused(ADMIN, path).await;
    }
    let denied = world.audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_DENIED");
    assert_eq!(denied.len(), 4, "{denied:?}");
    for (_, entry) in &denied[2..] {
        assert_eq!(entry["api_read"]["path"], "/all-scans");
    }

    // A read the platform failed to answer is not recorded as one it answered.
    world.grant(vec![scope(SCANS, None)]).await;
    let (status, _) = world.read(ADMIN, "/broken").await.expect("broken");
    assert_eq!(status, 500);
    assert_eq!(
        world
            .audit
            .of("EXTERNAL_PLUGIN_HOST_OPERATION_SUCCEEDED")
            .len(),
        2
    );
    let failed = world.audit.of("EXTERNAL_PLUGIN_HOST_OPERATION_FAILED");
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0].1["api_read"]["path"], "/broken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_permissions_can_be_limited_to_some_projects() {
    let Some(mut world) = world("limiting host permissions").await else {
        return;
    };
    let all = vec![
        PluginHostPermission::ProjectsRead,
        PluginHostPermission::EnvironmentsRead,
        PluginHostPermission::DeploymentsRead,
        PluginHostPermission::EventsRead,
    ];
    world.requested = RequestedAccess {
        capabilities: vec![PluginCapability::ApiRead],
        host_permissions: all.clone(),
        api_permissions: Vec::new(),
    };
    let grant = |permission_projects| PluginGrantConfig {
        permissions: all.clone(),
        permission_projects,
        ..Default::default()
    };
    let calls = |of: Scanned| {
        vec![
            PlatformCallRequest::GetProject(GetProject {
                project_id: of.project,
            }),
            PlatformCallRequest::ListEnvironments(ListEnvironments {
                project_id: of.project,
            }),
            PlatformCallRequest::GetEnvironment(GetEnvironment {
                environment_id: of.environment,
            }),
            PlatformCallRequest::GetDeployment(GetDeployment {
                deployment_id: of.deployment,
            }),
            PlatformCallRequest::GetLastDeployment(GetLastDeployment {
                project_id: of.project,
                environment_id: None,
            }),
            PlatformCallRequest::ListDeployments(ListDeployments {
                project_id: of.project,
                environment_id: None,
                limit: None,
            }),
        ]
    };
    let projects = |answer: PlatformCallResponse| match answer {
        PlatformCallResponse::ListProjects(projects) => projects
            .into_iter()
            .map(|project| project.id)
            .collect::<Vec<_>>(),
        other => panic!("unexpected answer {other:?}"),
    };
    let list = || PlatformCallRequest::ListProjects(ListProjects {});

    // Not limited, as every grant before this was.
    world
        .grants
        .update(PLUGIN, grant(None))
        .await
        .expect("grant");
    for call in calls(world.a).into_iter().chain(calls(world.b)) {
        assert!(world.send(call).await.is_ok());
    }
    assert_eq!(
        projects(world.send(list()).await.expect("projects")),
        vec![world.a.project, world.b.project]
    );

    let limits = ["projects_read", "environments_read", "deployments_read"]
        .into_iter()
        .map(|permission| scope(permission, Some(vec![world.b.project])))
        .chain([scope("events_read", Some(vec![world.b.project]))])
        .collect::<Vec<_>>();
    let limited = world
        .grants
        .update(PLUGIN, grant(Some(limits)))
        .await
        .expect("limit");
    for call in calls(world.b) {
        assert!(world.send(call).await.is_ok());
    }
    for call in calls(world.a) {
        let name = call.method_name();
        let refused = world.send(call).await.expect_err(name);
        assert_eq!(
            refused.reason,
            Some(DenialReason::NotGrantedForProject),
            "{name}"
        );
    }
    assert_eq!(
        projects(world.send(list()).await.expect("projects")),
        vec![world.b.project]
    );
    assert!(limited.config.delivers_event_of(Some(world.b.project)));
    assert!(!limited.config.delivers_event_of(Some(world.a.project)));
    assert!(!limited.config.delivers_event_of(None));

    // A client that does not know limits keeps them.
    world
        .grants
        .update(PLUGIN, grant(None))
        .await
        .expect("an older client saves");
    assert_eq!(
        projects(world.send(list()).await.expect("projects")),
        vec![world.b.project]
    );

    // And the plugin can see what it has.
    let PlatformCallResponse::GetHostCapabilities(capabilities) = world
        .send(PlatformCallRequest::GetHostCapabilities(
            GetHostCapabilities {},
        ))
        .await
        .expect("capabilities")
    else {
        panic!("capabilities");
    };
    assert_eq!(capabilities.permissions, all);
    assert!(capabilities.api_permissions.is_empty());
}
