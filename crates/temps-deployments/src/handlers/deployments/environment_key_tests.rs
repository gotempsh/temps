// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What an API key scoped to one environment reaches of a deployment,
//! through the router and against a real database.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_auth::{ApiKeyScope, AuthContext, Permission};
use temps_entities::{deployment_jobs, deployments, environments, projects, types::JobStatus};
use temps_test_utils::TestDatabase;
use tower::ServiceExt;

use super::tests::{
    create_test_app_state_for_http, create_test_auth_context, create_test_request_metadata,
};

/// A deployment ID no test row has.
const MISSING: i32 = 987_654;

struct Fixture {
    app: Router,
    project: i32,
    environment: i32,
    sibling_environment: i32,
    own: i32,
    sibling: i32,
    _logs: tempfile::TempDir,
    _database: TestDatabase,
}

struct Answer {
    status: StatusCode,
    headers: Vec<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| panic!("not JSON: {}", self.body))
    }
}

async fn environment(db: &DatabaseConnection, project: i32, name: &str) -> i32 {
    let subdomain = format!("{name}-{}", uuid::Uuid::new_v4().simple());
    environments::ActiveModel {
        project_id: Set(project),
        name: Set(name.to_string()),
        slug: Set(name.to_string()),
        host: Set(format!("{subdomain}.localhost")),
        subdomain: Set(subdomain),
        upstreams: Set(Default::default()),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert environment")
    .id
}

/// A deployment that failed, with one job, on an image that deployment
/// `built_by` built: its reason and the job's texts, outputs and log name it.
async fn deployment(
    db: &DatabaseConnection,
    logs: &std::path::Path,
    project: i32,
    environment: i32,
    built_by: i32,
) -> i32 {
    let id = deployments::ActiveModel {
        project_id: Set(project),
        environment_id: Set(environment),
        slug: Set(format!("deployment-{}", uuid::Uuid::new_v4())),
        state: Set("failed".to_string()),
        cancelled_reason: Set(Some(format!("cannot run shop-{built_by}:latest"))),
        metadata: Set(Some(Default::default())),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert deployment")
    .id;
    deployment_jobs::ActiveModel {
        deployment_id: Set(id),
        job_id: Set("build_image".to_string()),
        job_type: Set("BuildImageJob".to_string()),
        name: Set("Build Image".to_string()),
        log_id: Set(format!("log-{id}")),
        description: Set(Some(format!(
            "Promote: deploy image shop-{built_by}:latest"
        ))),
        error_message: Set(Some(format!("cannot run shop-{built_by}:latest"))),
        status: Set(JobStatus::Failure),
        outputs: Set(Some(serde_json::json!({
            "reused_image_from_deployment_id": built_by,
            "image_tag": format!("shop-{built_by}:latest"),
        }))),
        ..Default::default()
    }
    .insert(db)
    .await
    .expect("insert job");
    std::fs::write(
        logs.join(format!("log-{id}.log")),
        format!(
            "log of {id}\nReused image from deployment #{built_by} of this project\n\
             Starting shop-{built_by}:latest\n"
        ),
    )
    .expect("write log");
    id
}

/// One project with two environments and a deployment in each; `None` where
/// there is no container runtime to run the test database in. Any other
/// failure to set it up fails the test.
async fn fixture() -> Option<Fixture> {
    let database = match TestDatabase::with_migrations().await {
        Ok(database) => database,
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) => {
            println!("Skipping environment key route test: {error}");
            return None;
        }
        Err(error) => panic!("set up the test database: {error:#}"),
    };
    let db: Arc<DatabaseConnection> = database.connection_arc();
    let logs = tempfile::tempdir().expect("create log directory");
    let project = projects::ActiveModel {
        name: Set("Shop".to_string()),
        slug: Set("shop".to_string()),
        repo_name: Set("shop".to_string()),
        repo_owner: Set("acme".to_string()),
        directory: Set(".".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(temps_entities::preset::Preset::Static),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("insert project")
    .id;
    let own_environment = environment(&db, project, "staging").await;
    let sibling_environment = environment(&db, project, "production").await;
    let sibling = deployment(&db, logs.path(), project, sibling_environment, MISSING).await;
    let own = deployment(&db, logs.path(), project, own_environment, sibling).await;
    let state = create_test_app_state_for_http(db, logs.path().to_path_buf()).await;
    Some(Fixture {
        app: super::configure_routes().with_state(state),
        project,
        environment: own_environment,
        sibling_environment,
        own,
        sibling,
        _logs: logs,
        _database: database,
    })
}

impl Fixture {
    fn key(&self, environment_id: Option<i32>, permissions: Vec<Permission>) -> AuthContext {
        let user = create_test_auth_context()
            .require_user()
            .expect("test user")
            .clone();
        AuthContext::new_api_key(user, None, Some(permissions), "ci".to_string(), 1)
            .with_api_key_scope(Some(ApiKeyScope {
                project_id: self.project,
                environment_id,
            }))
    }

    fn reads(&self, deployment: i32) -> [String; 3] {
        let base = format!("/projects/{}/deployments/{deployment}", self.project);
        [
            base.clone(),
            format!("{base}/jobs"),
            format!("{base}/jobs/build_image/logs"),
        ]
    }

    async fn send(&self, auth: &AuthContext, method: Method, path: &str) -> Answer {
        self.send_as(auth, method, path, None).await
    }

    /// `reported` is the path the scope's path rule judges instead of `path`.
    async fn send_as(
        &self,
        auth: &AuthContext,
        method: Method,
        path: &str,
        reported: Option<&str>,
    ) -> Answer {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("build request");
        request.extensions_mut().insert(auth.clone());
        request
            .extensions_mut()
            .insert(create_test_request_metadata());
        if let Some(reported) = reported {
            request.extensions_mut().insert(axum::extract::OriginalUri(
                reported.parse().expect("valid URI"),
            ));
        }
        let response = self
            .app
            .clone()
            .oneshot(request)
            .await
            .expect("route responds");
        let status = response.status();
        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| format!("{name}: {value:?}"))
            .collect();
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        Answer {
            status,
            headers,
            body: String::from_utf8(body.to_vec()).expect("UTF-8 body"),
        }
    }
}

#[tokio::test]
async fn an_environment_key_reads_its_own_deployment_and_nothing_of_a_sibling() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let key = fixture.key(Some(fixture.environment), vec![Permission::DeploymentsRead]);
    let [deployment, jobs, logs] = fixture.reads(fixture.own);

    let answer = fixture.send(&key, Method::GET, &deployment).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.json()["id"], fixture.own);
    assert_eq!(answer.json()["environment_id"], fixture.environment);
    assert!(!answer.body.contains("production"), "{}", answer.body);
    let unnamed = "cannot run [another deployment's image]";
    assert_eq!(answer.json()["cancelled_reason"], unnamed);

    let answer = fixture.send(&key, Method::GET, &jobs).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(answer.json()["total"], 1);
    assert_eq!(answer.json()["jobs"][0]["job_id"], "build_image");
    let job = &answer.json()["jobs"][0];
    assert!(job["outputs"].is_null());
    assert_eq!(
        job["description"],
        "Promote: deploy image [another deployment's image]"
    );
    assert_eq!(job["error_message"], unnamed);

    let answer = fixture.send(&key, Method::GET, &logs).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
    assert_eq!(
        answer.body,
        format!(
            "log of {}\nReused image from another deployment of this project\n\
             Starting [another deployment's image]\n",
            fixture.own
        )
    );

    for path in fixture.reads(fixture.own) {
        let answer = fixture.send(&key, Method::HEAD, &path).await;
        assert_eq!(answer.status, StatusCode::OK, "HEAD {path}");
    }
}

#[tokio::test]
async fn a_sibling_environments_deployment_looks_like_a_missing_one() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let key = fixture.key(Some(fixture.environment), vec![Permission::DeploymentsRead]);
    for method in [Method::GET, Method::HEAD] {
        for (sibling, missing) in fixture
            .reads(fixture.sibling)
            .into_iter()
            .zip(fixture.reads(MISSING))
        {
            let there = fixture.send(&key, method.clone(), &sibling).await;
            let nowhere = fixture.send(&key, method.clone(), &missing).await;
            assert_eq!(there.status, StatusCode::NOT_FOUND, "{method} {sibling}");
            assert_eq!(nowhere.status, StatusCode::NOT_FOUND, "{method} {missing}");
            // The ID the caller sent is the only difference, and it can be of
            // another length. Only the ID after "deployment" is replaced: a
            // fresh database can give the project the same number.
            let comparable = |answer: &Answer, id: i32| {
                let mut headers = answer.headers.clone();
                headers.retain(|header| !header.starts_with("content-length"));
                let named = format!("deployment {id} ");
                assert!(!headers.iter().any(|header| header.contains(&named)));
                (headers, answer.body.replace(&named, "deployment ID "))
            };
            assert_eq!(
                comparable(&there, fixture.sibling),
                comparable(&nowhere, MISSING),
                "{method} {sibling}"
            );
        }
    }
}

#[tokio::test]
async fn an_environment_key_without_deployments_read_is_refused() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let key = fixture.key(
        Some(fixture.environment),
        vec![Permission::DeploymentsCreate],
    );
    for path in fixture.reads(fixture.own) {
        let answer = fixture.send(&key, Method::GET, &path).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{path}");
        assert_eq!(
            answer.json()["required_permission"],
            "deployments:read",
            "{path}"
        );
    }
}

#[tokio::test]
async fn an_environment_key_stays_refused_everywhere_else_on_a_deployment() {
    let Some(fixture) = fixture().await else {
        return;
    };
    // Every permission, so only the scope can refuse.
    let key = fixture.key(
        Some(fixture.environment),
        vec![
            Permission::DeploymentsRead,
            Permission::DeploymentsWrite,
            Permission::DeploymentsCreate,
            Permission::DeploymentsDelete,
            Permission::EnvironmentsRead,
            Permission::EnvironmentsWrite,
            Permission::EnvironmentsDelete,
        ],
    );
    let project = format!("/projects/{}", fixture.project);
    let own = format!("{project}/deployments/{}", fixture.own);
    for (method, path) in [
        (Method::GET, format!("{project}/deployments")),
        (Method::GET, format!("{project}/last-deployment")),
        (Method::POST, format!("{own}/cancel")),
        (Method::POST, format!("{own}/rollback")),
        (Method::POST, format!("{own}/promote")),
        (Method::POST, format!("{own}/pause")),
        (Method::POST, format!("{own}/resume")),
        (Method::DELETE, format!("{own}/teardown")),
        (
            Method::GET,
            format!("{own}/jobs/build_image/failure-report"),
        ),
        (
            Method::POST,
            format!("{own}/jobs/build_image/failure-report"),
        ),
        (Method::GET, format!("{own}/jobs/build_image/logs/tail")),
        (Method::GET, format!("{own}/container-logs")),
        (Method::GET, format!("{own}/container-logs/1")),
    ] {
        let answer = fixture.send(&key, method.clone(), &path).await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            answer.json()["title"],
            "API Key Scope Denied",
            "{method} {path}"
        );
    }
}

#[tokio::test]
async fn project_keys_and_sessions_read_every_environment_as_before() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let project_key = fixture.key(None, vec![Permission::DeploymentsRead]);
    for auth in [project_key, create_test_auth_context()] {
        for (id, environment) in [
            (fixture.own, fixture.environment),
            (fixture.sibling, fixture.sibling_environment),
        ] {
            let [deployment, jobs, logs] = fixture.reads(id);
            let answer = fixture.send(&auth, Method::GET, &deployment).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            assert_eq!(answer.json()["environment_id"], environment);
            let reason = answer.json()["cancelled_reason"].to_string();
            assert!(reason.contains("shop-"), "{reason}");
            let answer = fixture.send(&auth, Method::GET, &jobs).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            assert!(
                answer.json()["jobs"][0]["outputs"]["reused_image_from_deployment_id"].is_i64()
            );
            let answer = fixture.send(&auth, Method::GET, &logs).await;
            assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
            assert!(
                answer.body.contains("Reused image from deployment #"),
                "{}",
                answer.body
            );
        }
        let answer = fixture
            .send(
                &auth,
                Method::GET,
                &format!("/projects/{}/deployments", fixture.project),
            )
            .await;
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.body);
        assert_eq!(answer.json()["total"], 2);
    }
}

/// `project_scope_guard!` on the handlers that lacked it: a key of another
/// project is refused by the guard itself. The scope's path rule, which would
/// answer first, is shown a path of the key's own project.
#[tokio::test]
async fn the_project_guard_refuses_a_key_of_another_project_on_its_own() {
    let Some(fixture) = fixture().await else {
        return;
    };
    let user = create_test_auth_context()
        .require_user()
        .expect("test user")
        .clone();
    let key = AuthContext::new_api_key(
        user,
        Some(temps_auth::Role::Admin),
        None,
        "ci".to_string(),
        1,
    )
    .with_api_key_scope(Some(ApiKeyScope {
        project_id: fixture.project + 1,
        environment_id: None,
    }));
    let reported = format!("/api/projects/{}/deployments", fixture.project + 1);
    let project = format!("/projects/{}", fixture.project);
    let own = format!("{project}/deployments/{}", fixture.own);
    for (method, path) in [
        (Method::GET, format!("{own}/jobs")),
        (Method::DELETE, format!("{project}/asset-cache")),
        (
            Method::DELETE,
            format!("{project}/environments/{}/asset-cache", fixture.environment),
        ),
        (Method::POST, format!("{own}/pause")),
        (Method::POST, format!("{own}/resume")),
        (Method::POST, format!("{own}/cancel")),
        (Method::DELETE, format!("{own}/teardown")),
    ] {
        let answer = fixture
            .send_as(&key, method.clone(), &path, Some(&reported))
            .await;
        assert_eq!(answer.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(
            answer.json()["title"],
            "Cross-Project Access Denied",
            "{method} {path}"
        );
    }
}
