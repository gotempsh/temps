// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A deploy request (remote image, uploaded image, static bundle) whose
//! client disconnects after its deployment is committed: the deployment is
//! still planned, and a planning failure still recorded and announced, once.
//!
//! The request is a task running what the handlers await once the row is
//! committed, and the disconnect is that task aborted, which drops its
//! future as Axum drops a handler's. Where the request is when the client
//! leaves is pinned with database locks held by the test.

use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    ActiveModelTrait, ConnectionTrait, DatabaseBackend, DatabaseConnection, DatabaseTransaction,
    EntityTrait, Set, Statement, TransactionTrait,
};
use temps_core::docker_socket_grant::DeployCaller;
use temps_core::AuditContext;
use temps_entities::deployments::{self, DeploymentMetadata};
use temps_entities::types::Hosting;
use temps_entities::upstream_config::UpstreamList;
use temps_entities::{environments, projects};
use temps_test_utils::TestDatabase;

use super::super::{start_committed_deployment, CommittedDeployment};
use crate::handlers::audit::DeployFromStaticAudit;
use crate::handlers::deployments::tests::create_test_app_state_for_http;
use crate::handlers::types::AppState;

/// A committed, pending deployment of a project planning refuses (it is
/// hosted outside Temps), next to a pending neighbour of the same
/// environment that nothing here may touch.
struct Committed {
    // Dropping the test database removes its schema.
    _test_db: TestDatabase,
    temp_dir: std::path::PathBuf,
    db: Arc<DatabaseConnection>,
    state: Arc<AppState>,
    events: Box<dyn temps_core::JobReceiver>,
    environment: environments::Model,
    deployment: deployments::Model,
    neighbour: deployments::Model,
}

impl Drop for Committed {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.temp_dir).ok();
    }
}

impl Committed {
    /// `None` (the test skips) only when no container runtime is available.
    async fn new() -> Option<Self> {
        let test_db = match TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping client disconnect test: {error}");
                return None;
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        };
        let db = test_db.connection_arc();
        let temp_dir =
            std::env::temp_dir().join(format!("client_disconnect_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&temp_dir).expect("create temp dir");
        let state = create_test_app_state_for_http(db.clone(), temp_dir.clone()).await;

        let project = projects::ActiveModel {
            name: Set("Bundle project".to_string()),
            slug: Set("bundle-project".to_string()),
            repo_name: Set("bundle-repo".to_string()),
            repo_owner: Set("bundle-owner".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            preset: Set(temps_entities::preset::Preset::Static),
            hosting: Set(Hosting::External),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            subdomain: Set(format!("bundle-project-{}", project.id)),
            host: Set(format!("bundle-project-{}.localhost", project.id)),
            upstreams: Set(UpstreamList::default()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("insert environment");
        let pending = |slug: &str| deployments::ActiveModel {
            project_id: Set(project.id),
            environment_id: Set(environment.id),
            slug: Set(slug.to_string()),
            state: Set("pending".to_string()),
            metadata: Set(Some(DeploymentMetadata::default())),
            ..Default::default()
        };
        let deployment = pending("bundle-project-committed")
            .insert(db.as_ref())
            .await
            .expect("insert the committed deployment");
        let neighbour = pending("bundle-project-next")
            .insert(db.as_ref())
            .await
            .expect("insert the neighbour deployment");
        let events = state.queue_service.subscribe();
        Some(Self {
            _test_db: test_db,
            temp_dir,
            db,
            state,
            events,
            environment,
            deployment,
            neighbour,
        })
    }

    /// The request from where its deployment is committed, as a task.
    fn request(&self) -> tokio::task::JoinHandle<()> {
        let committed = CommittedDeployment {
            deployment: self.deployment.clone(),
            environment_name: self.environment.name.clone(),
            caller: DeployCaller::from_instance_admin(true),
            deployed_project: None,
            audit: Box::new(DeployFromStaticAudit {
                context: AuditContext {
                    user_id: 1,
                    ip_address: None,
                    user_agent: "test".to_string(),
                },
                project_id: self.deployment.project_id,
                environment_id: self.deployment.environment_id,
                deployment_id: self.deployment.id,
            }),
        };
        let state = self.state.clone();
        tokio::spawn(async move {
            let _ = start_committed_deployment(state, committed).await;
        })
    }

    async fn state_of(&self, deployment_id: i32) -> deployments::Model {
        deployments::Entity::find_by_id(deployment_id)
            .one(self.db.as_ref())
            .await
            .expect("read the deployment")
            .expect("the deployment is kept")
    }

    /// The next `DeploymentFailed` published within `wait`, skipping other
    /// events.
    async fn next_failure(&mut self, wait: Duration) -> Option<temps_core::DeploymentFailedJob> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Err(_elapsed) => return None,
                Ok(Ok(temps_core::Job::DeploymentFailed(event))) => return Some(event),
                Ok(Ok(_)) => continue,
                Ok(Err(error)) => panic!("the event queue failed: {error}"),
            }
        }
    }

    /// The failure of the committed deployment is recorded and announced
    /// exactly once within `wait`, and the neighbour is left pending.
    async fn assert_failed_and_announced_once(&mut self, wait: Duration) {
        let event = self
            .next_failure(wait)
            .await
            .expect("DeploymentFailed is published after the client left");
        assert_eq!(event.deployment_id, self.deployment.id);
        assert_eq!(event.project_id, self.deployment.project_id);
        assert_eq!(event.environment_id, self.environment.id);
        assert_eq!(event.environment_name, self.environment.name);
        assert!(
            self.next_failure(Duration::from_millis(500))
                .await
                .is_none(),
            "the failure of deployment {} was announced twice",
            self.deployment.id
        );
        let failed = self.state_of(self.deployment.id).await;
        assert_eq!(failed.state, "failed");
        assert!(failed.finished_at.is_some());
        let untouched = self.state_of(self.neighbour.id).await;
        assert_eq!(untouched.state, "pending");
        assert_eq!(untouched.cancelled_reason, None);
    }
}

/// A transaction holding `lock`, and the backend that runs it.
async fn holding(db: &DatabaseConnection, lock: &str) -> (DatabaseTransaction, i32) {
    let transaction = db.begin().await.expect("begin the locking transaction");
    let backend = transaction
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .expect("read the backend")
        .expect("one row")
        .try_get::<i32>("", "pid")
        .expect("the backend's pid");
    transaction
        .execute_unprepared(lock)
        .await
        .expect("take the lock");
    (transaction, backend)
}

/// Wait until a statement is waiting on a lock `backend` holds.
async fn until_blocked_by(db: &DatabaseConnection, backend: i32) {
    let blocked = Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT count(*) AS blocked FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
        [backend.into()],
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let waiting = db
            .query_one(blocked.clone())
            .await
            .expect("read the waiting statements")
            .expect("one row")
            .try_get::<i64>("", "blocked")
            .expect("a count");
        if waiting > 0 {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "nothing waited on the lock held by backend {backend}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The handlers awaited the settlement of a deployment they could not plan
/// on the request's own future. A client that left once `failed` was
/// committed, while the settlement was still reading for its announcement,
/// dropped it before `DeploymentFailed` was sent, and nothing could send it
/// later: the row had ended. The settlement runs on its own task now.
///
/// The request is held at the write (a lock on its row), every table read
/// after the write is locked, the write is let through, and the client
/// leaves once `failed` is committed: nothing is announced yet. When the
/// reads go through, the failure is announced, once.
#[tokio::test]
async fn a_client_that_leaves_once_the_failure_is_committed_does_not_lose_its_event() {
    let Some(mut committed) = Committed::new().await else {
        return;
    };
    let db = committed.db.clone();
    let deployment_id = committed.deployment.id;
    let (write_held, writer_blocker) = holding(
        db.as_ref(),
        &format!("SELECT id FROM deployments WHERE id = {deployment_id} FOR UPDATE"),
    )
    .await;

    let request = committed.request();
    until_blocked_by(db.as_ref(), writer_blocker).await;
    let (reads_held, _) = holding(
        db.as_ref(),
        "LOCK TABLE environments, projects IN ACCESS EXCLUSIVE MODE",
    )
    .await;
    write_held.commit().await.expect("let the write through");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while committed.state_of(deployment_id).await.state != "failed" {
        assert!(
            tokio::time::Instant::now() < deadline,
            "deployment {deployment_id} was not recorded as failed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    request.abort();
    assert!(request.await.is_err_and(|gone| gone.is_cancelled()));
    assert!(
        committed
            .next_failure(Duration::from_millis(300))
            .await
            .is_none(),
        "the settlement was still waiting on a read when the client left"
    );

    reads_held.commit().await.expect("let the reads through");
    committed
        .assert_failed_and_announced_once(Duration::from_secs(20))
        .await;
}

/// The same for a client that leaves while the deployment is being planned
/// (here with the planner waiting on a locked table): it used to stay
/// `pending` for good, with nothing to run it or fail it. Planning goes on
/// without the client, and its failure is recorded and announced.
#[tokio::test]
async fn a_client_that_leaves_during_planning_does_not_strand_the_deployment() {
    let Some(mut committed) = Committed::new().await else {
        return;
    };
    let db = committed.db.clone();
    let (planning_held, planner_blocker) = holding(
        db.as_ref(),
        "LOCK TABLE environments IN ACCESS EXCLUSIVE MODE",
    )
    .await;

    let request = committed.request();
    until_blocked_by(db.as_ref(), planner_blocker).await;
    request.abort();
    assert!(request.await.is_err_and(|gone| gone.is_cancelled()));
    assert_eq!(
        committed.state_of(committed.deployment.id).await.state,
        "pending"
    );

    planning_held.commit().await.expect("let planning go on");
    committed
        .assert_failed_and_announced_once(Duration::from_secs(20))
        .await;
}
