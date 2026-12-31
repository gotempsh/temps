// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Changing a service follows the caller's role in the projects the service
//! is linked to.

use super::container_import_tests::{caller, send, state_with, Closed};
use super::service_access_tests::{service, statements};
use axum::{http::StatusCode, response::IntoResponse, Router};
use sea_orm::{DatabaseBackend, DatabaseConnection, MockDatabase};
use std::sync::Arc;
use temps_auth::{AuthContext, Permission, Role};
use temps_core::problemdetails::{PermissionDenialKind, PermissionDenialMarker};
use temps_entities::{external_services, project_services, TeamRole};

type CheckResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Checker = Option<Arc<dyn temps_core::ProjectAccessChecker>>;

const SERVICE: i32 = 17;
const PROJECT: i32 = 1;
const OTHER_PROJECT: i32 = 2;
/// The user `caller` signs in.
const CALLER: i32 = 42;

/// The caller's permissions in each project. A project that is not listed has
/// no roles set up, so everyone may open it.
struct InProjects(Vec<(i32, Vec<String>)>);

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for InProjects {
    async fn user_can_access_project(&self, _: i32, _: i32) -> CheckResult<bool> {
        Ok(true)
    }
    async fn effective_project_permissions(
        &self,
        _: i32,
        project_id: i32,
    ) -> CheckResult<Option<Vec<String>>> {
        let listed = self.0.iter().find(|(project, _)| *project == project_id);
        Ok(listed.map(|(_, permissions)| permissions.clone()))
    }
}

fn role_permissions(role: TeamRole) -> Vec<String> {
    let permissions = temps_teams::fixed_role_permissions(role);
    permissions.iter().map(ToString::to_string).collect()
}

fn roles(roles: &[(i32, TeamRole)]) -> Checker {
    let roles = roles.iter();
    let permissions = roles.map(|(project, role)| (*project, role_permissions(*role)));
    Some(Arc::new(InProjects(permissions.collect())))
}

struct Change {
    method: &'static str,
    path: &'static str,
    body: &'static str,
    /// How many statements its access checks send when they let it through.
    checks: usize,
}

/// A change that is let through after reading the service and its links.
const fn change(method: &'static str, path: &'static str, body: &'static str) -> Change {
    Change {
        method,
        path,
        body,
        checks: 2,
    }
}

/// Every request that changes a service through its id, and needs the role in
/// one of the projects the service is linked to.
const CHANGES: &[Change] = &[
    change("PUT", "", r#"{"parameters":{}}"#),
    change("DELETE", "", ""),
    change("POST", "/start", ""),
    change("POST", "/stop", ""),
    change("POST", "/upgrade", r#"{"docker_image":"postgres:18"}"#),
    // Reads the source and its links too. The database answers the same.
    Change {
        checks: 4,
        ..change("POST", "/migrate-s3", r#"{"source_service_id":18}"#)
    },
    change("POST", "/retry", r#"{"members":[]}"#),
    change("POST", "/members", r#"{"role":"replica"}"#),
    change("DELETE", "/members/3", ""),
    change("POST", "/members/3/promote", ""),
    change("PATCH", "/resources", "{}"),
    change("PUT", "/log-ingestion", "{}"),
    change("PATCH", "/metrics/enable", r#"{"enabled":false}"#),
    change(
        "POST",
        "/metrics/alert-rules",
        r#"{"name":"Connections","metric_name":"pg.connections","threshold":5,"comparator":">","severity":"warning","for_duration_secs":60,"enabled":true}"#,
    ),
    change("PUT", "/metrics/alert-rules/3", r#"{"enabled":false}"#),
    change("DELETE", "/metrics/alert-rules/3", ""),
    change("POST", "/pg-stat-statements/enable", ""),
    change("POST", "/pg-stat-statements/reset", r#"{"confirm":true}"#),
];

/// Needs the role in every project the service is linked to, so it reads the
/// links once more.
const DELETE_AND_UNLINK: Change = Change {
    checks: 3,
    ..change("DELETE", "?unlink=true", "")
};

fn link(id: i32, project_id: i32) -> project_services::Model {
    let now = chrono::Utc::now();
    project_services::Model {
        id,
        project_id,
        service_id: SERVICE,
        database_provisioning_mode: "project_environment".to_string(),
        custom_database_name: None,
        env_aliases: serde_json::json!({}),
        created_at: now,
        updated_at: now,
    }
}

/// A database that has the service and its links, for a request whose access
/// checks send `checks` statements.
fn database(
    service: &external_services::Model,
    linked_to: &[i32],
    checks: usize,
) -> Arc<DatabaseConnection> {
    let links: Vec<_> = (1..).zip(linked_to).map(|(id, p)| link(id, *p)).collect();
    let mut db = MockDatabase::new(DatabaseBackend::Postgres);
    for _ in 0..checks / 2 {
        db = db
            .append_query_results([vec![service.clone()]])
            .append_query_results([links.clone()]);
    }
    if checks % 2 == 1 {
        db = db.append_query_results([links]);
    }
    Arc::new(db.into_connection())
}

fn router(db: &Arc<DatabaseConnection>, checker: Checker) -> Router {
    let docker = temps_core::DockerHandle::disabled("control-plane", "service permission test");
    super::handlers::configure_routes()
        .merge(super::pg_stat_statements_handlers::configure_routes())
        .with_state(state_with(db.clone(), checker, docker))
}

/// A key of a member that may do everything there is to do with services, so
/// that only the project role can refuse it.
fn member() -> AuthContext {
    let user = caller(Role::User).user.expect("a session has a user");
    AuthContext::new_api_key(
        user,
        None,
        Some(vec![
            Permission::ExternalServicesRead,
            Permission::ExternalServicesWrite,
            Permission::ExternalServicesDelete,
            Permission::SecretsRead,
        ]),
        "services".to_string(),
        5,
    )
}

#[derive(Debug, PartialEq)]
enum Answer {
    /// Refused once the service and its projects were looked up, with nothing
    /// read or written after that.
    Refused,
    /// Every access check had its answer and the handler went on to do its
    /// work, whatever came of it: there is no Docker here, and the database
    /// has nothing else to say.
    LetThrough,
    Other(String),
}

async fn ask(
    service: &external_services::Model,
    linked_to: &[i32],
    checker: Checker,
    auth: AuthContext,
    change: &Change,
) -> Answer {
    let db = database(service, linked_to, change.checks);
    let uri = format!("/external-services/{SERVICE}{}", change.path);
    let body = change.body.to_string();
    let (status, body) = send(&router(&db, checker), auth, change.method, &uri, body).await;
    let sent = statements(&db);
    // A check whose own lookup fails sends nothing after it.
    if status != StatusCode::FORBIDDEN && sent.len() > change.checks {
        Answer::LetThrough
    } else if status == StatusCode::FORBIDDEN
        && sent.len() == 2
        && sent.iter().all(|statement| statement.starts_with("SELECT"))
    {
        Answer::Refused
    } else {
        Answer::Other(format!("{status}: {body} after {sent:?}"))
    }
}

/// Ask for every change and compare the answers.
async fn assert_every_change(
    what: &str,
    service: &external_services::Model,
    linked_to: &[i32],
    checker: Checker,
    auth: AuthContext,
    expected: Answer,
) {
    let mut wrong = Vec::new();
    // With one project or none, one of them is all of them.
    let unlink = (linked_to.len() < 2).then_some(&DELETE_AND_UNLINK);
    for change in CHANGES.iter().chain(unlink) {
        let answer = ask(service, linked_to, checker.clone(), auth.clone(), change).await;
        if answer != expected {
            wrong.push(format!("{} {}: {answer:?}", change.method, change.path));
        }
    }
    assert!(wrong.is_empty(), "{what}:\n{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_change_needs_a_project_role_that_allows_it() {
    let service = service(SERVICE, "team-db");
    for (role, expected) in [
        (TeamRole::Owner, Answer::LetThrough),
        (TeamRole::Admin, Answer::LetThrough),
        (TeamRole::Deployer, Answer::Refused),
        (TeamRole::Viewer, Answer::Refused),
    ] {
        let checker = roles(&[(PROJECT, role)]);
        let what = format!("{role:?}");
        assert_every_change(&what, &service, &[PROJECT], checker, member(), expected).await;
    }
}

/// Of a service linked to several projects, the role in any one is enough.
#[tokio::test]
async fn a_role_in_one_of_the_linked_projects_is_enough() {
    let service = service(SERVICE, "shared-db");
    let linked_to = [PROJECT, OTHER_PROJECT];
    for (role, expected) in [
        (TeamRole::Admin, Answer::LetThrough),
        (TeamRole::Deployer, Answer::Refused),
    ] {
        let checker = roles(&[(PROJECT, TeamRole::Viewer), (OTHER_PROJECT, role)]);
        let what = format!("viewer and {role:?}");
        assert_every_change(&what, &service, &linked_to, checker, member(), expected).await;
    }
}

/// Deleting a service together with its links takes the role in every project
/// it is linked to.
#[tokio::test]
async fn deleting_a_service_with_its_links_needs_the_role_in_every_project() {
    let service = service(SERVICE, "shared-db");
    let linked_to = [PROJECT, OTHER_PROJECT];
    let checker = |role| roles(&[(PROJECT, role), (OTHER_PROJECT, TeamRole::Admin)]);

    let answer = ask(
        &service,
        &linked_to,
        checker(TeamRole::Admin),
        member(),
        &DELETE_AND_UNLINK,
    );
    assert_eq!(answer.await, Answer::LetThrough);

    let db = database(&service, &linked_to, DELETE_AND_UNLINK.checks);
    let router = router(&db, checker(TeamRole::Viewer));
    let uri = format!("/external-services/{SERVICE}?unlink=true");
    let (status, body) = send(&router, member(), "DELETE", &uri, String::new()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["title"], "Project Permission Denied", "{body}");
    assert_eq!(
        body["required_permission"], "external_services:write",
        "{body}"
    );
    // The links were read a second time, and nothing was deleted.
    let sent = statements(&db);
    assert_eq!(sent.len(), DELETE_AND_UNLINK.checks, "{sent:?}");
    assert!(
        sent.iter().all(|sent| sent.starts_with("SELECT")),
        "{sent:?}"
    );
}

#[tokio::test]
async fn project_roles_do_not_bind_administrators_or_projects_without_them() {
    let service = service(SERVICE, "team-db");
    let viewer = || roles(&[(PROJECT, TeamRole::Viewer)]);
    for (what, checker, auth) in [
        ("administrator", viewer(), caller(Role::Admin)),
        (
            "platform administrator",
            viewer(),
            caller(Role::PlatformAdmin),
        ),
        ("project without roles", roles(&[]), member()),
        ("nothing decides on projects", None, member()),
    ] {
        let through = Answer::LetThrough;
        assert_every_change(what, &service, &[PROJECT], checker, auth, through).await;
    }
}

#[tokio::test]
async fn a_service_without_a_project_is_its_creators_to_change() {
    let mut service = service(SERVICE, "new-db");
    for (creator, expected) in [
        (Some(CALLER), Answer::LetThrough),
        (Some(CALLER + 1), Answer::Refused),
        (None, Answer::Refused),
    ] {
        service.created_by_user_id = creator;
        let checker = roles(&[(PROJECT, TeamRole::Owner)]);
        let what = format!("created by {creator:?}");
        assert_every_change(&what, &service, &[], checker, member(), expected).await;
    }
}

/// A signed-in member, and a change the database can carry out.
#[tokio::test]
async fn a_refused_change_leaves_the_service_as_it_was() {
    for (role, expected, updates) in [
        (TeamRole::Admin, StatusCode::OK, 1),
        (TeamRole::Deployer, StatusCode::FORBIDDEN, 0),
        (TeamRole::Viewer, StatusCode::FORBIDDEN, 0),
    ] {
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service(SERVICE, "team-db")]])
                .append_query_results([vec![link(1, PROJECT)]])
                .append_query_results([vec![service(SERVICE, "team-db")]])
                .append_exec_results([sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                }])
                .into_connection(),
        );
        let router = router(&db, roles(&[(PROJECT, role)]));
        let uri = format!("/external-services/{SERVICE}/metrics/enable");
        let body = r#"{"enabled":false}"#.to_string();
        let (status, body) = send(&router, caller(Role::User), "PATCH", &uri, body).await;
        assert_eq!(status, expected, "{role:?}: {body}");
        let sent = statements(&db);
        let updated = sent.iter().filter(|sent| sent.starts_with("UPDATE"));
        assert_eq!(updated.count(), updates, "{role:?}: {sent:?}");
    }
}

/// A check on demand counts towards the alerts and can start repairs, so it
/// needs the same role as the other changes. Reading the health does not.
#[tokio::test]
async fn a_health_check_on_demand_needs_a_role_that_allows_changes() {
    // Past the access check the answer is that nothing monitors here.
    let unmonitored = StatusCode::SERVICE_UNAVAILABLE;
    let closed: Checker = Some(Arc::new(Closed(PROJECT)));
    for (checker, expected) in [
        (roles(&[(PROJECT, TeamRole::Owner)]), unmonitored),
        (roles(&[(PROJECT, TeamRole::Admin)]), unmonitored),
        (
            roles(&[(PROJECT, TeamRole::Deployer)]),
            StatusCode::FORBIDDEN,
        ),
        (roles(&[(PROJECT, TeamRole::Viewer)]), StatusCode::FORBIDDEN),
        (roles(&[]), unmonitored),
        (closed, StatusCode::FORBIDDEN),
    ] {
        let db = database(&service(SERVICE, "team-db"), &[PROJECT], 2);
        let uri = format!("/external-services/{SERVICE}/health-check");
        let auth = caller(Role::User);
        let router = router(&db, checker);
        let (status, body) = send(&router, auth, "POST", &uri, String::new()).await;
        assert_eq!(status, expected, "{body}");
    }
}

/// The copy writes to one service and only reads the other.
#[tokio::test]
async fn an_s3_copy_needs_the_write_only_where_it_writes() {
    const SOURCE: i32 = 18;
    let writer = || role_permissions(TeamRole::Admin);
    let reader = || role_permissions(TeamRole::Viewer);
    let without_services = || vec![Permission::ProjectsRead.to_string()];
    // Refused at the target after two statements, at the source after four.
    for (target, source, refused) in [
        (writer(), reader(), None),
        (reader(), writer(), Some(("external_services:write", 2))),
        (
            writer(),
            without_services(),
            Some(("external_services:read", 4)),
        ),
    ] {
        let mut source_link = link(2, OTHER_PROJECT);
        source_link.service_id = SOURCE;
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![service(SERVICE, "target")]])
                .append_query_results([vec![link(1, PROJECT)]])
                .append_query_results([vec![service(SOURCE, "source")]])
                .append_query_results([vec![source_link]])
                .into_connection(),
        );
        let permissions = vec![(PROJECT, target), (OTHER_PROJECT, source)];
        let router = router(&db, Some(Arc::new(InProjects(permissions))));
        let uri = format!("/external-services/{SERVICE}/migrate-s3");
        let body = format!(r#"{{"source_service_id":{SOURCE}}}"#);
        let (status, body) = send(&router, caller(Role::User), "POST", &uri, body).await;
        let sent = statements(&db);
        let Some((permission, checks)) = refused else {
            assert_ne!(status, StatusCode::FORBIDDEN, "{body}");
            assert!(sent.len() > 4, "{sent:?}");
            continue;
        };
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["title"], "Forbidden", "{body}");
        let detail = body["detail"].as_str().unwrap_or_default();
        assert!(detail.contains(permission), "{body}");
        // Only the access checks read anything; the copy was not started.
        assert_eq!(sent.len(), checks, "{sent:?}");
        assert!(
            sent.iter().all(|sent| sent.starts_with("SELECT")),
            "{sent:?}"
        );
    }
}

/// Fails the lookup of the permissions or, for projects without roles, of the
/// membership.
struct FailingLookup {
    of_membership: bool,
}

const LOOKUP_ERROR: &str = "query for project batch [1, 2] failed: no route to database";

#[async_trait::async_trait]
impl temps_core::ProjectAccessChecker for FailingLookup {
    async fn user_can_access_project(&self, _: i32, _: i32) -> CheckResult<bool> {
        Err(LOOKUP_ERROR.into())
    }
    async fn effective_project_permissions(
        &self,
        _: i32,
        _: i32,
    ) -> CheckResult<Option<Vec<String>>> {
        match self.of_membership {
            true => Ok(None),
            false => Err(LOOKUP_ERROR.into()),
        }
    }
}

/// The answer to a caller who asks to change the service in `db`, which is
/// linked to two projects if it is there.
async fn refusal(db: DatabaseConnection, checker: Checker) -> axum::response::Response {
    let docker = temps_core::DockerHandle::disabled("control-plane", "service permission test");
    let state = state_with(Arc::new(db), checker, docker);
    let write = Permission::ExternalServicesWrite;
    super::metrics_handlers::assert_service_permission_for_caller(SERVICE, &member(), &state, write)
        .await
        .expect_err("not allowed")
        .into_response()
}

fn shared_service() -> DatabaseConnection {
    MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([vec![service(SERVICE, "shared-db")]])
        .append_query_results([vec![link(1, PROJECT), link(2, OTHER_PROJECT)]])
        .into_connection()
}

/// One entry for the request, whatever the number of linked projects: the
/// permission, and not which projects were looked at.
#[tokio::test]
async fn a_refused_change_is_recorded_with_the_permission_it_needs() {
    let checker = roles(&[
        (PROJECT, TeamRole::Viewer),
        (OTHER_PROJECT, TeamRole::Deployer),
    ]);
    let response = refusal(shared_service(), checker).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let marker = response.extensions().get::<PermissionDenialMarker>();
    let marker = marker.expect("the refusal is marked");
    assert_eq!(marker.kind(), PermissionDenialKind::ProjectPermission);
    assert_eq!(
        marker.required_permission(),
        Some("external_services:write")
    );
}

#[tokio::test]
async fn an_unknown_service_is_not_recorded_as_a_refusal() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<external_services::Model>::new()])
        .into_connection();
    let response = refusal(db, roles(&[])).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(response
        .extensions()
        .get::<PermissionDenialMarker>()
        .is_none());
}

/// The reason is in the log of the server. The answer says what could not be
/// done, and it is not recorded as a refusal.
#[tokio::test]
async fn a_failed_role_lookup_is_answered_without_its_cause() {
    for (of_membership, detail) in [
        (
            false,
            "Could not verify project permissions; please try again",
        ),
        (true, "Could not verify project access; please try again"),
    ] {
        let checker: Checker = Some(Arc::new(FailingLookup { of_membership }));
        let response = refusal(shared_service(), checker).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response
            .extensions()
            .get::<PermissionDenialMarker>()
            .is_none());
        let body = axum::body::to_bytes(response.into_body(), 1 << 16).await;
        let body = String::from_utf8_lossy(&body.expect("a body")).to_string();
        assert!(body.contains(detail), "{body}");
        for cause in ["[1, 2]", "batch", "no route to database"] {
            assert!(!body.contains(cause), "{body}");
        }
    }
}

/// Connection credentials are for the project in the path, so that is the
/// project whose role counts.
#[tokio::test]
async fn runtime_credentials_need_the_role_in_the_project_they_are_for() {
    for (named, other, let_through) in [
        (TeamRole::Admin, TeamRole::Viewer, true),
        (TeamRole::Deployer, TeamRole::Admin, false),
        (TeamRole::Viewer, TeamRole::Owner, false),
    ] {
        let service = service(SERVICE, "shared-db");
        let db = database(&service, &[PROJECT, OTHER_PROJECT], 2);
        let router = router(&db, roles(&[(PROJECT, named), (OTHER_PROJECT, other)]));
        let uri = format!(
            "/external-services/{SERVICE}/projects/{PROJECT}/environments/5/runtime-credentials"
        );
        let (status, body) = send(&router, member(), "POST", &uri, String::new()).await;
        assert_eq!(status != StatusCode::FORBIDDEN, let_through, "{body}");
        let sent = statements(&db).len();
        assert_eq!(sent > 0, let_through, "{named:?}: {sent} statements");
    }
}

/// The checks that decide by the caller's role in a project, or are for
/// administrators only.
const DECIDES_BY_ROLE: &[&str] = &[
    "assert_service_permission_for_caller(",
    "project_permission_guard!(",
    "require_instance_admin(",
];

/// Requests that are not GETs and still need no more than reading the service
/// (see `assert_service_owned_by_caller`), with the reason.
const READS_ONLY: &[(&str, &str)] = &[
    ("query_data", "a POST because the filter is in the body"),
    (
        "link_service_to_project",
        "the project it is linked to is checked by role, and the check of \
         the service is for deployment tokens, which have no role",
    ),
];

/// Every handler that takes a service id and is not a GET decides by the
/// caller's project role. A new one that does not is named here.
#[test]
fn every_handler_that_changes_a_service_checks_the_project_role() {
    // Tests run in the directory of their package, wherever that is now; the
    // path it was compiled at may be gone.
    let handlers = std::path::Path::new("src/handlers");
    let mut checked = Vec::new();
    let mut wrong = Vec::new();
    for entry in std::fs::read_dir(handlers).expect("the handlers directory") {
        let path = entry.expect("a handlers file").path();
        let source = std::fs::read_to_string(&path).expect("a source file");
        for operation in source.split("\n#[utoipa::path(").skip(1) {
            let (attribute, rest) = operation.split_once("\n)]").expect("the attribute ends");
            let words: Vec<&str> = attribute.split([',', ' ', '\n']).collect();
            let on_a_service = ["{id}", "{service_id}"]
                .iter()
                .any(|id| attribute.contains(&format!("\"/external-services/{id}")));
            if !on_a_service || words.contains(&"get") {
                continue;
            }
            let (_, handler) = rest.split_once("async fn ").expect("a handler");
            let name = handler.split('(').next().unwrap_or_default().to_string();
            let body = handler.split("\n}\n").next().unwrap_or_default();
            let by_role = DECIDES_BY_ROLE.iter().any(|check| body.contains(check));
            let by_access = body.contains("assert_service_owned_by_caller(");
            let reads_only = READS_ONLY.iter().any(|(reader, _)| *reader == name);
            if (!by_role || by_access) && !reads_only {
                wrong.push(format!("{} in {}", name, path.display()));
            }
            checked.push(name);
        }
    }
    assert!(
        wrong.is_empty(),
        "check the caller's project role with `assert_service_permission_for_caller`, \
         or list the handler in `READS_ONLY` if it changes nothing:\n{}",
        wrong.join("\n")
    );
    for name in ["update_service", "enable_pg_stat_statements"]
        .iter()
        .chain(READS_ONLY.iter().map(|(name, _)| name))
    {
        assert!(
            checked.iter().any(|found| found == name),
            "{name}: {checked:?}"
        );
    }
    assert!(checked.len() >= 30, "{}: {checked:?}", checked.len());
}
