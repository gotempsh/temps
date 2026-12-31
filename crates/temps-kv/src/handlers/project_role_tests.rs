// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Changing what a project stores follows the caller's role in that project.

use super::{configure_routes, KvAppState};
use crate::error::KvError;
use crate::services::{KvConnectionSource, KvService};
use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use std::sync::Arc;
use temps_authz::{ApiKeyScope, AuthContext, Permission, Role};
use temps_entities::{deployment_tokens::DeploymentTokenPermission, TeamRole};
use temps_providers::{
    externalsvc::RedisService, managed_names::ManagedServiceNames, ExternalServiceManager,
};
use tower::ServiceExt;

type CheckResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Checker = Option<Arc<dyn temps_core::ProjectAccessChecker>>;

const PROJECT: i32 = 7;
const OTHER_PROJECT: i32 = 8;

/// The caller's role in [`PROJECT`]; `None` when it has no roles set up, so
/// everyone may open it. Nobody may open any other project.
struct InProject(Option<TeamRole>);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for InProject {
    async fn user_can_access_project(&self, _: i32, project_id: i32) -> CheckResult<bool> {
        Ok(project_id == PROJECT)
    }
    async fn effective_project_permissions(
        &self,
        _: i32,
        project_id: i32,
    ) -> CheckResult<Option<Vec<String>>> {
        Ok(self.0.filter(|_| project_id == PROJECT).map(|role| {
            temps_teams::fixed_role_permissions(role)
                .iter()
                .map(ToString::to_string)
                .collect()
        }))
    }
}

/// For callers whose project role is never looked up.
struct NeverAsked;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for NeverAsked {
    async fn user_can_access_project(&self, _: i32, _: i32) -> CheckResult<bool> {
        Err("the project role was looked up".into())
    }
}

/// Fails every lookup.
struct Unreachable;

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for Unreachable {
    async fn user_can_access_project(&self, _: i32, _: i32) -> CheckResult<bool> {
        Err("no database".into())
    }
    async fn effective_project_permissions(
        &self,
        _: i32,
        _: i32,
    ) -> CheckResult<Option<Vec<String>>> {
        Err("no database".into())
    }
}

fn in_project(role: Option<TeamRole>) -> Checker {
    Some(Arc::new(InProject(role)))
}

struct NoAudit;

#[async_trait::async_trait]
impl temps_core::AuditLogger for NoAudit {
    async fn create_audit_log(
        &self,
        _: &dyn temps_core::AuditOperation,
    ) -> temps_core::AuditResult<()> {
        Ok(())
    }
}

fn router(checker: Checker) -> Router {
    router_on(None, checker)
}

/// The routes, on the store at `connections` instead of one that is not there.
fn router_on(connections: Option<Arc<dyn KvConnectionSource>>, checker: Checker) -> Router {
    let db =
        Arc::new(sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres).into_connection());
    let encryption = Arc::new(temps_core::EncryptionService::new_from_password(
        "project role test",
    ));
    let config = temps_config::ServerConfig::new(
        "127.0.0.1:3000".to_string(),
        "postgresql://test".to_string(),
        None,
        Some("127.0.0.1:8000".to_string()),
    )
    .expect("a configuration");
    // A client that is never used: nothing here starts a container.
    let docker =
        bollard::Docker::connect_with_http("http://127.0.0.1:1", 1, bollard::API_DEFAULT_VERSION)
            .expect("a client");
    let redis = Arc::new(RedisService::new(
        "redis-test".to_string(),
        Arc::new(docker),
    ));
    configure_routes().with_state(Arc::new(KvAppState {
        kv_service: Arc::new(KvService::with_connection_source(
            connections.unwrap_or_else(|| redis.clone()),
        )),
        redis_service: redis,
        external_service_manager: Arc::new(ExternalServiceManager::new_with_handle(
            db.clone(),
            encryption.clone(),
            Arc::new(temps_core::DockerHandle::disabled(
                "control-plane",
                "project role test",
            )),
            true,
            Arc::new(temps_dns::DnsRegistry::new(db.clone())),
        )),
        managed_names: Arc::new(ManagedServiceNames::new(
            db.clone(),
            Arc::new(temps_config::ConfigService::new(Arc::new(config), db)),
            encryption,
        )),
        audit_service: Arc::new(NoAudit),
        project_access_checker: checker,
    }))
}

struct Call {
    method: &'static str,
    path: &'static str,
    body: &'static str,
    /// The permissions it takes, no more and no less.
    needs: &'static [Permission],
}

const fn post(path: &'static str, body: &'static str, needs: &'static [Permission]) -> Call {
    Call {
        method: "POST",
        path,
        body,
        needs,
    }
}

const READ: &[Permission] = &[Permission::KvRead];
const WRITE: &[Permission] = &[Permission::KvWrite];
const DELETE: &[Permission] = &[Permission::KvDelete];

const SET: Call = post("/kv/set", r#"{"key":"k","value":1,"project_id":$P}"#, WRITE);
const INCR: Call = post("/kv/incr", r#"{"key":"k","project_id":$P}"#, WRITE);
const INCR_BY: Call = post(
    "/kv/incr",
    r#"{"key":"k","amount":5,"project_id":$P}"#,
    WRITE,
);
const EXPIRE: Call = post(
    "/kv/expire",
    r#"{"key":"k","seconds":60,"project_id":$P}"#,
    WRITE,
);
const DEL: Call = post("/kv/del", r#"{"keys":["k"],"project_id":$P}"#, DELETE);

const WRITES: &[Call] = &[SET, INCR, INCR_BY, EXPIRE];
const CHANGES: &[Call] = &[SET, INCR, INCR_BY, EXPIRE, DEL];
const READS: &[Call] = &[
    post("/kv/get", r#"{"key":"k","project_id":$P}"#, READ),
    post("/kv/ttl", r#"{"key":"k","project_id":$P}"#, READ),
    post("/kv/keys", r#"{"pattern":"*","project_id":$P}"#, READ),
];

fn user() -> temps_entities::users::Model {
    let now = chrono::Utc::now();
    temps_entities::users::Model {
        id: 42,
        name: "Test User".to_string(),
        email: "test@example.com".to_string(),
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

/// An API key that may do everything there is to do with the store, so that
/// only the project role can refuse it.
fn key() -> AuthContext {
    key_with(vec![
        Permission::KvRead,
        Permission::KvWrite,
        Permission::KvDelete,
    ])
}

fn key_with(permissions: Vec<Permission>) -> AuthContext {
    AuthContext::new_api_key(user(), None, Some(permissions), "store".to_string(), 5)
}

fn deployment_token(permissions: Vec<DeploymentTokenPermission>) -> AuthContext {
    AuthContext::new_deployment_token(PROJECT, None, None, 3, "app".to_string(), permissions)
}

#[derive(Debug, PartialEq)]
enum Answer {
    /// 403, before the store was reached.
    Refused,
    /// The store was asked. There is none here, so that is all it can do.
    ReachedStore,
    Other(String),
}

/// The status, the content type and the body of the answer.
async fn send(
    router: Router,
    auth: Option<AuthContext>,
    call: &Call,
    project: Option<i32>,
) -> (StatusCode, String, String) {
    let project = project.map_or("null".to_string(), |id| id.to_string());
    let mut request = Request::builder()
        .method(call.method)
        .uri(call.path.replace("$P", &project))
        .header("content-type", "application/json")
        .body(Body::from(call.body.replace("$P", &project)))
        .expect("a request");
    if let Some(auth) = auth {
        request.extensions_mut().insert(auth);
    }
    let response = router.oneshot(request).await.expect("a response");
    let status = response.status();
    let content_type = response.headers().get("content-type");
    let content_type = content_type.map(|value| String::from_utf8_lossy(value.as_bytes()).into());
    let body = axum::body::to_bytes(response.into_body(), 1 << 16)
        .await
        .expect("a body");
    let body = String::from_utf8_lossy(&body).to_string();
    (status, content_type.unwrap_or_default(), body)
}

async fn ask(checker: Checker, auth: AuthContext, call: &Call, project: Option<i32>) -> Answer {
    let (status, _, body) = send(router(checker), Some(auth), call, project).await;
    if status == StatusCode::FORBIDDEN {
        Answer::Refused
    } else if status == StatusCode::SERVICE_UNAVAILABLE && body.contains("Connection Failed") {
        Answer::ReachedStore
    } else {
        Answer::Other(format!("{status}: {body}"))
    }
}

/// Make every call for [`PROJECT`] and compare the answers.
async fn assert_each(
    what: &str,
    calls: &[Call],
    checker: Checker,
    auth: AuthContext,
    expected: Answer,
) {
    let mut wrong = Vec::new();
    for call in calls {
        let answer = ask(checker.clone(), auth.clone(), call, Some(PROJECT)).await;
        if answer != expected {
            wrong.push(format!("{} {}: {answer:?}", call.method, call.path));
        }
    }
    assert!(wrong.is_empty(), "{what}:\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_change_needs_a_project_role_that_allows_it() {
    for (role, expected) in [
        (TeamRole::Owner, Answer::ReachedStore),
        (TeamRole::Admin, Answer::ReachedStore),
        (TeamRole::Deployer, Answer::Refused),
        (TeamRole::Viewer, Answer::Refused),
    ] {
        let what = format!("{role:?}");
        assert_each(&what, CHANGES, in_project(Some(role)), key(), expected).await;
    }
}

/// The built-in role of an account signed in to the console.
#[tokio::test]
async fn a_signed_in_member_changes_what_their_project_role_allows() {
    for (role, expected) in [
        (TeamRole::Admin, Answer::ReachedStore),
        (TeamRole::Deployer, Answer::Refused),
        (TeamRole::Viewer, Answer::Refused),
    ] {
        // `User` cannot delete in any project.
        let auth = AuthContext::new_session(user(), Role::User);
        let what = format!("{role:?}");
        assert_each(&what, WRITES, in_project(Some(role)), auth, expected).await;
    }
}

#[tokio::test]
async fn every_project_role_can_read() {
    for role in [
        TeamRole::Owner,
        TeamRole::Admin,
        TeamRole::Deployer,
        TeamRole::Viewer,
    ] {
        let what = format!("{role:?}");
        let reached = Answer::ReachedStore;
        assert_each(&what, READS, in_project(Some(role)), key(), reached).await;
    }
}

#[tokio::test]
async fn project_roles_do_not_bind_administrators_or_projects_without_them() {
    let session = |role| AuthContext::new_session(user(), role);
    for (what, checker, auth) in [
        (
            "administrator",
            in_project(Some(TeamRole::Viewer)),
            session(Role::Admin),
        ),
        (
            "platform administrator",
            in_project(Some(TeamRole::Viewer)),
            session(Role::PlatformAdmin),
        ),
        ("project without roles", in_project(None), key()),
        ("nothing decides on projects", None, key()),
    ] {
        for calls in [CHANGES, READS] {
            let reached = Answer::ReachedStore;
            assert_each(what, calls, checker.clone(), auth.clone(), reached).await;
        }
    }
}

/// How applications use the store. Their token names the project, whatever
/// the request says, and no project role is looked up.
#[tokio::test]
async fn a_deployment_token_uses_the_store_of_its_project() {
    use DeploymentTokenPermission::{FullAccess, KvDelete, KvRead, KvWrite};
    let checker = || -> Checker { Some(Arc::new(NeverAsked)) };
    for permissions in [vec![FullAccess], vec![KvRead, KvWrite, KvDelete]] {
        for calls in [CHANGES, READS] {
            for project in [None, Some(PROJECT), Some(OTHER_PROJECT)] {
                for call in calls {
                    let auth = deployment_token(permissions.clone());
                    let answer = ask(checker(), auth, call, project).await;
                    assert_eq!(
                        answer,
                        Answer::ReachedStore,
                        "{} {}",
                        call.method,
                        call.path
                    );
                }
            }
        }
    }
    let reader = deployment_token(vec![KvRead]);
    assert_each(
        "read-only token",
        CHANGES,
        checker(),
        reader,
        Answer::Refused,
    )
    .await;
}

#[tokio::test]
async fn a_request_for_a_project_the_caller_cannot_open_is_refused() {
    let checker = in_project(Some(TeamRole::Owner));
    for call in CHANGES.iter().chain(READS) {
        let answer = ask(checker.clone(), key(), call, Some(OTHER_PROJECT)).await;
        assert_eq!(answer, Answer::Refused, "{} {}", call.method, call.path);
    }
}

/// A key confined to a project does not reach these routes at all.
#[tokio::test]
async fn a_key_confined_to_a_project_is_refused_before_the_handlers() {
    let scope = ApiKeyScope::from_ids(Some(PROJECT), None).expect("a scope");
    let auth = key().with_api_key_scope(scope);
    for call in CHANGES.iter().chain(READS) {
        let method = call.method.parse().expect("a method");
        let path = call.path.replace("$P", &PROJECT.to_string());
        let path = path.split('?').next().unwrap_or_default();
        let answer = temps_authz::api_key_scope::enforce_api_key_request(
            &auth,
            &method,
            &format!("/api{path}"),
        );
        assert!(answer.is_err(), "{} {}", call.method, call.path);
    }
}

/// Each request takes its own permissions: with any other combination, a key
/// or a deployment token is refused.
#[tokio::test]
async fn each_request_takes_exactly_its_own_permissions() {
    let all = [
        (Permission::KvRead, DeploymentTokenPermission::KvRead),
        (Permission::KvWrite, DeploymentTokenPermission::KvWrite),
        (Permission::KvDelete, DeploymentTokenPermission::KvDelete),
    ];
    for combination in 0..1 << all.len() {
        let held = all.iter().enumerate();
        let held = held.filter(|(bit, _)| combination & (1 << bit) != 0);
        let (key, token): (Vec<_>, Vec<_>) = held.map(|(_, held)| held.clone()).unzip();
        for call in CHANGES.iter().chain(READS) {
            let enough = call.needs.iter().all(|needed| key.contains(needed));
            for auth in [key_with(key.clone()), deployment_token(token.clone())] {
                let checker = in_project(Some(TeamRole::Admin));
                let answer = ask(checker, auth, call, Some(PROJECT)).await;
                let expected = match enough {
                    true => Answer::ReachedStore,
                    false => Answer::Refused,
                };
                assert_eq!(
                    answer, expected,
                    "{} {} with {key:?}",
                    call.method, call.path
                );
            }
        }
    }
}

/// Send `call` for [`PROJECT`] and read the answer as a problem document.
async fn problem(checker: Checker, auth: Option<AuthContext>, call: &Call) -> (StatusCode, String) {
    let (status, content_type, body) = send(router(checker), auth, call, Some(PROJECT)).await;
    assert_eq!(content_type, "application/problem+json", "{body}");
    let body: serde_json::Value = serde_json::from_str(&body).expect("a problem document");
    let text = |field: &str| body[field].as_str().unwrap_or_default().to_string();
    (status, format!("{}: {}", text("title"), text("detail")))
}

#[tokio::test]
async fn a_refusal_explains_itself() {
    for call in CHANGES {
        let (status, why) = problem(in_project(None), None, call).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{} {}",
            call.method,
            call.path
        );
        assert!(why.starts_with("Authentication Required: "), "{why}");

        let viewer = in_project(Some(TeamRole::Viewer));
        let (status, why) = problem(viewer, Some(key()), call).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{} {}",
            call.method,
            call.path
        );
        let needed = call.needs.last().expect("a permission").to_string();
        assert!(why.contains(&needed), "{why}");
    }
}

/// When the role cannot be looked up, nothing is changed.
#[tokio::test]
async fn a_failed_role_lookup_does_not_reach_the_store() {
    for call in CHANGES.iter().chain(READS) {
        let checker: Checker = Some(Arc::new(Unreachable));
        match ask(checker, key(), call, Some(PROJECT)).await {
            Answer::Other(answer) => assert!(answer.starts_with("500"), "{answer}"),
            answer => panic!("{} {}: {answer:?}", call.method, call.path),
        }
    }
}

/// Stands in for Redis: notes each command it is sent and answers it as if
/// the key was there.
struct FakeRedis {
    address: std::net::SocketAddr,
    commands: Arc<std::sync::Mutex<Vec<String>>>,
}

impl FakeRedis {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a port");
        let address = listener.local_addr().expect("an address");
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let noted = commands.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer_commands(stream, noted.clone()));
            }
        });
        Self { address, commands }
    }

    /// The commands so far, without the client introducing itself.
    fn commands(&self) -> Vec<String> {
        let commands = self.commands.lock().expect("the commands");
        let commands = commands.iter().filter(|sent| !sent.starts_with("CLIENT"));
        commands.cloned().collect()
    }
}

async fn answer_commands(
    stream: tokio::net::TcpStream,
    noted: Arc<std::sync::Mutex<Vec<String>>>,
) -> Option<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (read, mut write) = stream.into_split();
    let mut lines = BufReader::new(read).lines();
    // `*<n>`, then for each of the `n` arguments a line with its length and
    // one with the argument.
    while let Some(count) = lines.next_line().await.ok()? {
        let mut arguments = Vec::new();
        for _ in 0..count.strip_prefix('*')?.parse::<usize>().ok()? {
            lines.next_line().await.ok()?;
            arguments.push(lines.next_line().await.ok()??);
        }
        let answer = match arguments.first()?.as_str() {
            "SET" | "CLIENT" => "+OK\r\n",
            _ => ":1\r\n",
        };
        noted.lock().ok()?.push(arguments.join(" "));
        write.write_all(answer.as_bytes()).await.ok()?;
    }
    Some(())
}

#[async_trait::async_trait]
impl KvConnectionSource for FakeRedis {
    async fn connection(&self) -> Result<redis::aio::ConnectionManager, KvError> {
        let client = redis::Client::open(format!("redis://{}", self.address))?;
        Ok(redis::aio::ConnectionManager::new(client).await?)
    }
}

#[tokio::test]
async fn an_allowed_change_is_made_and_a_refused_one_is_not() {
    for (call, answer, command) in [
        (SET, r#"{"result":"OK"}"#, "SET kv:p7:k 1"),
        (INCR, r#"{"value":1}"#, "INCRBY kv:p7:k 1"),
        (INCR_BY, r#"{"value":1}"#, "INCRBY kv:p7:k 5"),
        (EXPIRE, r#"{"success":true}"#, "EXPIRE kv:p7:k 60"),
        (DEL, r#"{"deleted":1}"#, "DEL kv:p7:k"),
    ] {
        let store = Arc::new(FakeRedis::start().await);
        let router = |role| router_on(Some(store.clone()), in_project(Some(role)));

        let refused = send(router(TeamRole::Viewer), Some(key()), &call, Some(PROJECT)).await;
        assert_eq!(refused.0, StatusCode::FORBIDDEN, "{}", refused.2);
        assert_eq!(store.commands(), [""; 0], "{}", call.path);

        let (status, _, body) =
            send(router(TeamRole::Admin), Some(key()), &call, Some(PROJECT)).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, answer),
            "{}",
            call.path
        );
        assert_eq!(store.commands(), [command], "{}", call.path);
    }
}
