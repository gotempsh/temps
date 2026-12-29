// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Rebuilding the access rules of project logins after a restore that could
//! not do it itself.
//!
//! The replay of a whole-server PostgreSQL dump removes those rules, and the
//! restore rebuilds them once the replay ended. When Docker does not say that it
//! ended, or Temps restarts meanwhile, apps that use a project login stay locked
//! out. `restore_runs.login_rules` remembers it, and [`rebuild_login_rules`]
//! finishes the work once the replay is known to have ended. Until then no other
//! in-place restore may start on the service: two replays would overlap.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, ConnectionTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::restore_runs::{
    Column, Entity, Model, LOGIN_RULES_NOT_REBUILT, LOGIN_RULES_REMOVED,
};
use temps_providers::services::ExternalServiceError;
use temps_providers::ExternalServiceManager;
use tracing::info;

use super::restore::{find_active_destructive_run, RestoreError, ACTIVE_RESTORE_STATUSES};

/// What was added to the message of a run once its rules were rebuilt.
const REBUILT_NOTE: &str = "Update: the restore has ended since, and Temps rebuilt the access of \
                            the project logins. Check the data before using the database.";

/// The database a restore wrote into.
#[async_trait]
pub trait RestoredDatabaseServer: Send + Sync {
    /// Whether the replay of a dump may still be running. An error means that
    /// it could not be told.
    async fn replay_may_run(&self, service_id: i32) -> Result<bool, ExternalServiceError>;

    /// Rebuild the access rules of its project logins.
    async fn rebuild_login_rules(&self, service_id: i32) -> Result<(), ExternalServiceError>;
}

#[async_trait]
impl RestoredDatabaseServer for Arc<ExternalServiceManager> {
    async fn replay_may_run(&self, service_id: i32) -> Result<bool, ExternalServiceError> {
        self.postgres_dump_replay_may_run(service_id).await
    }

    async fn rebuild_login_rules(&self, service_id: i32) -> Result<(), ExternalServiceError> {
        self.rebuild_postgres_login_rules(service_id).await
    }
}

/// A run whose rules are still to be rebuilt, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingLoginRules {
    pub restore_run_id: i32,
    pub service_id: i32,
    pub reason: String,
}

/// Outcome of one [`rebuild_login_rules`] pass.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct LoginRulesReport {
    /// Runs whose rules were rebuilt.
    pub rebuilt: Vec<i32>,
    /// Runs to try again.
    pub waiting: Vec<WaitingLoginRules>,
}

/// The run whose replay may still be writing into `service_id`, if any.
pub(crate) async fn unconfirmed_replay<C: ConnectionTrait>(
    conn: &C,
    service_id: i32,
) -> Result<Option<Model>, RestoreError> {
    Ok(Entity::find()
        .filter(Column::SourceServiceId.eq(service_id))
        .filter(Column::LoginRules.eq(LOGIN_RULES_REMOVED))
        .one(conn)
        .await?)
}

/// Rebuild the rules of every run that left them to be rebuilt and whose replay
/// ended. A run that still has its worker is left to it. Reads only the runs with
/// something left to do.
pub async fn rebuild_login_rules(
    db: &DatabaseConnection,
    server: &dyn RestoredDatabaseServer,
) -> Result<LoginRulesReport, RestoreError> {
    let runs = Entity::find()
        .filter(Column::LoginRules.is_not_null())
        .filter(Column::Status.is_not_in(ACTIVE_RESTORE_STATUSES))
        .all(db)
        .await?;
    let mut report = LoginRulesReport::default();
    for run in runs {
        let service_id = run.source_service_id;
        let mut wait = |reason: String| {
            report.waiting.push(WaitingLoginRules {
                restore_run_id: run.id,
                service_id,
                reason,
            });
        };
        if run.login_rules.as_deref() == Some(LOGIN_RULES_REMOVED) {
            match server.replay_may_run(service_id).await {
                Ok(true) => {
                    wait("its replay is still running".to_string());
                    continue;
                }
                Err(error) => {
                    wait(format!("could not tell whether its replay ended: {error}"));
                    continue;
                }
                // Other restores need not wait for the rules.
                Ok(false) => settle(db, &run, Some(LOGIN_RULES_NOT_REBUILT), None).await?,
            }
        }
        // Its replay removes the rules again, and rebuilds them.
        if let Some(active) = find_active_destructive_run(db, service_id).await? {
            wait(format!("restore run {} is active", active.id));
            continue;
        }
        if let Err(error) = server.rebuild_login_rules(service_id).await {
            wait(format!("could not rebuild the rules: {error}"));
            continue;
        }
        let message = match run.error_message.as_deref() {
            Some(message) => format!("{message} {REBUILT_NOTE}"),
            None => REBUILT_NOTE.to_string(),
        };
        settle(db, &run, None, Some(message)).await?;
        info!(
            restore_run_id = run.id,
            service_id, "Rebuilt the access rules of the project logins after a restore"
        );
        report.rebuilt.push(run.id);
    }
    Ok(report)
}

/// Record what is left to do for `run`, unless its worker owns it again.
async fn settle(
    db: &DatabaseConnection,
    run: &Model,
    login_rules: Option<&str>,
    message: Option<String>,
) -> Result<(), RestoreError> {
    let mut update = Entity::update_many()
        .col_expr(Column::LoginRules, Expr::value(login_rules))
        .col_expr(Column::UpdatedAt, Expr::value(Utc::now()))
        .filter(Column::Id.eq(run.id))
        .filter(Column::Status.is_not_in(ACTIVE_RESTORE_STATUSES));
    if let Some(message) = message {
        update = update.col_expr(Column::ErrorMessage, Expr::value(message));
    }
    update.exec(db).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::restore::insert_restore_run;
    use super::super::restore_cancel::WorkerGate;
    use super::super::restore_reconcile::{
        active_restore_run_ids, reconcile_interrupted_restores, FenceTarget, NoWorkerRestores,
        RestoreHelperFence,
    };
    use super::*;
    use sea_orm::{ActiveModelTrait, NotSet, Set};
    use std::sync::Mutex;
    use temps_providers::externalsvc::restore_helper::{RestoreFenceError, RestoreFenceReport};
    use temps_providers::externalsvc::{LoginRules, RestoreGate};
    use temps_test_utils::TestDatabase;

    /// A database whose replay is as told, and that counts the rebuilds.
    struct Server {
        /// `None`: Docker does not answer.
        running: Mutex<Option<bool>>,
        rebuild_fails: Mutex<bool>,
        rebuilt: Mutex<Vec<i32>>,
    }

    impl Server {
        fn new(running: Option<bool>) -> Self {
            Self {
                running: Mutex::new(running),
                rebuild_fails: Mutex::new(false),
                rebuilt: Mutex::new(Vec::new()),
            }
        }

        fn rebuilt(&self) -> Vec<i32> {
            self.rebuilt.lock().expect("rebuilt").clone()
        }
    }

    fn unreachable(service_id: i32) -> ExternalServiceError {
        ExternalServiceError::DockerError {
            id: service_id,
            reason: "Docker does not answer".to_string(),
        }
    }

    #[async_trait]
    impl RestoredDatabaseServer for Server {
        async fn replay_may_run(&self, service_id: i32) -> Result<bool, ExternalServiceError> {
            let running = *self.running.lock().expect("running");
            running.ok_or_else(|| unreachable(service_id))
        }

        async fn rebuild_login_rules(&self, service_id: i32) -> Result<(), ExternalServiceError> {
            if *self.rebuild_fails.lock().expect("fails") {
                return Err(unreachable(service_id));
            }
            self.rebuilt.lock().expect("rebuilt").push(service_id);
            Ok(())
        }
    }

    struct NoHelpers;

    #[async_trait]
    impl RestoreHelperFence for NoHelpers {
        async fn fence(&self, _: &FenceTarget) -> Result<RestoreFenceReport, RestoreFenceError> {
            Ok(RestoreFenceReport::default())
        }
    }

    struct Fixture {
        db: TestDatabase,
        user_id: i32,
        service_id: i32,
        neighbour_id: i32,
    }

    impl Fixture {
        async fn new() -> Option<Self> {
            let db = match TestDatabase::with_migrations().await {
                Ok(db) => db,
                Err(error) => {
                    println!("TestDatabase unavailable, skipping: {error}");
                    return None;
                }
            };
            let user = temps_entities::users::ActiveModel {
                name: Set("Restore Tester".to_string()),
                email: Set("restore-tester@example.com".to_string()),
                password_hash: Set(Some("hash".to_string())),
                email_verified: Set(true),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .expect("insert the user");
            let mut ids = Vec::new();
            for name in ["orders", "billing"] {
                let service = temps_entities::external_services::ActiveModel {
                    name: Set(name.to_string()),
                    service_type: Set("postgres".to_string()),
                    status: Set("running".to_string()),
                    topology: Set("standalone".to_string()),
                    ..Default::default()
                };
                let service = service.insert(db.db.as_ref()).await.expect("a service");
                ids.push(service.id);
            }
            Some(Self {
                db,
                user_id: user.id,
                service_id: ids[0],
                neighbour_id: ids[1],
            })
        }

        fn conn(&self) -> &DatabaseConnection {
            self.db.db.as_ref()
        }

        /// Ask for an in-place restore, as the API does.
        async fn start(&self, service_id: i32) -> Result<Model, RestoreError> {
            let run = temps_entities::restore_runs::ActiveModel {
                id: NotSet,
                source_service_id: Set(service_id),
                mode: Set("in_place".to_string()),
                status: Set("running".to_string()),
                phase: Set("download".to_string()),
                parameter_overrides: Set(serde_json::json!({})),
                log_id: Set(uuid::Uuid::new_v4().to_string()),
                attempt: Set(1),
                created_by: Set(self.user_id),
                ..Default::default()
            };
            let key = temps_core::EncryptionService::new("test_encryption_key_1234567890ab")
                .expect("a key");
            insert_restore_run(self.conn(), &key, run, None, service_id, true).await
        }

        /// What the engine records as `run` goes on.
        async fn record(&self, run: &Model, states: &[LoginRules]) {
            let token = tokio_util::sync::CancellationToken::new();
            let gate = WorkerGate::new(
                self.conn(),
                run.id,
                token,
                true,
                "restore",
                "orders".to_string(),
            );
            for state in states {
                gate.record_login_rules(*state).await.expect("recorded");
            }
        }

        async fn fail(&self, run: &Model, message: &str) {
            Entity::update_many()
                .col_expr(Column::Status, Expr::value("failed"))
                .col_expr(Column::ErrorMessage, Expr::value(message))
                .filter(Column::Id.eq(run.id))
                .exec(self.conn())
                .await
                .expect("fail the run");
        }

        async fn run(&self, id: i32) -> Model {
            let run = Entity::find_by_id(id).one(self.conn()).await;
            run.expect("read").expect("the run")
        }

        async fn pass(&self, server: &Server) -> LoginRulesReport {
            rebuild_login_rules(self.conn(), server)
                .await
                .expect("a pass")
        }
    }

    /// Docker does not say how the replay ended, later that it did: the rules
    /// come back, and only then is another restore of the service accepted.
    #[tokio::test]
    async fn rules_are_rebuilt_once_the_replay_is_known_to_have_ended() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        let run = fixture.start(fixture.service_id).await.expect("accepted");
        fixture.record(&run, &[LoginRules::Removed]).await;
        let server = Server::new(Some(false));
        // Its worker still owns it.
        assert_eq!(fixture.pass(&server).await, LoginRulesReport::default());
        fixture.fail(&run, "It may still be running.").await;

        for running in [None, Some(true)] {
            *server.running.lock().expect("running") = running;
            let report = fixture.pass(&server).await;
            assert_eq!(report.waiting.len(), 1, "{running:?}: {report:?}");
            assert_eq!(report.waiting[0].restore_run_id, run.id);
            assert!(server.rebuilt().is_empty(), "{running:?}");
            let refused = fixture.start(fixture.service_id).await;
            assert!(
                matches!(
                    refused,
                    Err(RestoreError::EarlierRestoreMayRun { service_id, restore_run_id })
                        if service_id == fixture.service_id && restore_run_id == run.id
                ),
                "{running:?}: {refused:?}"
            );
        }
        // Another service is not held up.
        fixture.start(fixture.neighbour_id).await.expect("accepted");

        *server.running.lock().expect("running") = Some(false);
        let report = fixture.pass(&server).await;
        assert_eq!(report.rebuilt, [run.id]);
        assert_eq!(server.rebuilt(), [fixture.service_id]);
        let settled = fixture.run(run.id).await;
        assert_eq!(settled.login_rules, None);
        assert_eq!(settled.status, "failed");
        let message = settled.error_message.unwrap_or_default();
        assert!(message.starts_with("It may still be running."), "{message}");
        assert!(message.ends_with(REBUILT_NOTE), "{message}");

        // Once.
        assert_eq!(fixture.pass(&server).await, LoginRulesReport::default());
        assert_eq!(server.rebuilt().len(), 1);
        fixture.start(fixture.service_id).await.expect("accepted");
    }

    /// Temps restarts while the replay runs: the worker is gone, and what is left
    /// to do is still known.
    #[tokio::test]
    async fn a_restart_during_the_replay_does_not_forget_the_rules() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        let run = fixture.start(fixture.service_id).await.expect("accepted");
        fixture.record(&run, &[LoginRules::Removed]).await;

        let ids = active_restore_run_ids(fixture.conn()).await.expect("ids");
        reconcile_interrupted_restores(fixture.conn(), &ids, &NoHelpers, &NoWorkerRestores)
            .await
            .expect("reconciled");
        assert_eq!(fixture.run(run.id).await.status, "interrupted");
        let refused = fixture.start(fixture.service_id).await;
        assert!(matches!(
            refused,
            Err(RestoreError::EarlierRestoreMayRun { .. })
        ));

        let server = Server::new(Some(false));
        assert_eq!(fixture.pass(&server).await.rebuilt, [run.id]);
        assert_eq!(server.rebuilt(), [fixture.service_id]);
        fixture.start(fixture.service_id).await.expect("accepted");
    }

    /// Rules that cannot be rebuilt are tried again, but a replay that ended does
    /// not keep another restore, which may be what repairs the database, away.
    #[tokio::test]
    async fn rules_that_cannot_be_rebuilt_do_not_block_the_next_restore() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        let run = fixture.start(fixture.service_id).await.expect("accepted");
        fixture.record(&run, &[LoginRules::Removed]).await;
        fixture.fail(&run, "It may still be running.").await;
        let server = Server::new(Some(false));
        *server.rebuild_fails.lock().expect("fails") = true;
        assert_eq!(fixture.pass(&server).await.waiting.len(), 1);
        let waiting = fixture.run(run.id).await.login_rules;
        assert_eq!(waiting.as_deref(), Some(LOGIN_RULES_NOT_REBUILT));

        // Left alone while the next restore runs, which removes them again.
        *server.rebuild_fails.lock().expect("fails") = false;
        let next = fixture.start(fixture.service_id).await.expect("accepted");
        assert_eq!(fixture.pass(&server).await.waiting.len(), 1);
        assert!(server.rebuilt().is_empty());
        let states = [LoginRules::Removed, LoginRules::Rebuilt];
        fixture.record(&next, &states).await;
        assert_eq!(fixture.run(next.id).await.login_rules, None);
        fixture.fail(&next, "Failed otherwise.").await;
        assert_eq!(fixture.pass(&server).await.rebuilt, [run.id]);
    }
}
