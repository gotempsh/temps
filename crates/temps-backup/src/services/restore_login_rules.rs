// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Finding out that the replay of an in-place restore ended, and rebuilding the
//! access rules of project logins, when the restore could not do it itself.
//!
//! The replay of a whole-server PostgreSQL dump removes those rules, and the
//! restore rebuilds them once the replay ended. When Docker does not say that it
//! ended, or Temps restarts meanwhile, apps that use a project login stay locked
//! out, and nobody knows whether something still writes into the databases.
//! `restore_runs.login_rules` remembers it, and [`rebuild_login_rules`] finishes the
//! work.
//!
//! `removed` is a claim on the service: while a run has it, no in-place restore, no
//! data import and nothing else that writes into the databases starts (see
//! [`temps_providers::services::replay_that_may_run`]). A run has it from before its
//! replay starts until the rules are back, so "no replay is running" stays true from
//! the moment it was found out until then. In the container, the rules are written
//! under the lock that a replay holds, which also covers what takes no claim.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    TransactionTrait,
};
use temps_entities::external_services;
use temps_entities::restore_runs::{
    Column, Entity, Model, LOGIN_RULES_NOT_REBUILT, LOGIN_RULES_REMOVED,
};
use temps_providers::externalsvc::REPLAY_START_WINDOW;
use temps_providers::services::{replay_that_may_run, ExternalServiceError};
use temps_providers::ExternalServiceManager;
use tracing::info;

use super::restore::{find_active_destructive_run, RestoreError, ACTIVE_RESTORE_STATUSES};

/// What was added to the message of a run once its rules were rebuilt.
const REBUILT_NOTE: &str = "Update: the restore has ended since, and project logins can connect \
                            again. Check the data before using the database.";

/// The database a restore wrote into.
#[async_trait]
pub trait RestoredDatabaseServer: Send + Sync {
    /// Whether the replay of a dump may still be running. An error means that
    /// it could not be told.
    async fn replay_may_run(&self, service_id: i32) -> Result<bool, ExternalServiceError>;

    /// Rebuild the access rules of its project logins. Fails, and opens no login,
    /// when a replay is running.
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
        .order_by_asc(Column::Id)
        .all(db)
        .await?;
    let mut report = LoginRulesReport::default();
    for run in runs {
        match rebuild_for(db, server, &run).await? {
            Rebuild::Done => {
                info!(
                    restore_run_id = run.id,
                    service_id = run.source_service_id,
                    "The replay of a restore ended, and the project logins have their access"
                );
                report.rebuilt.push(run.id);
            }
            Rebuild::Wait(reason) => report.waiting.push(WaitingLoginRules {
                restore_run_id: run.id,
                service_id: run.source_service_id,
                reason,
            }),
        }
    }
    Ok(report)
}

/// How [`rebuild_for`] ended.
enum Rebuild {
    Done,
    Wait(String),
}

async fn rebuild_for(
    db: &DatabaseConnection,
    server: &dyn RestoredDatabaseServer,
    run: &Model,
) -> Result<Rebuild, RestoreError> {
    let service_id = run.source_service_id;
    // A replay recorded a moment ago may be about to start, without a lock yet.
    // Twice the time it has to do so, for clocks that differ.
    let age = Utc::now().signed_duration_since(run.updated_at);
    if run.login_rules.as_deref() == Some(LOGIN_RULES_REMOVED)
        && age.to_std().unwrap_or_default() < 2 * REPLAY_START_WINDOW
    {
        return Ok(Rebuild::Wait("its replay may just be starting".to_string()));
    }
    if let Some(reason) = claim(db, run).await? {
        return Ok(Rebuild::Wait(reason));
    }
    // From here on no other restore starts, so what the server says stays true.
    if let Some(reason) = replay_not_ended(server, service_id).await {
        return Ok(Rebuild::Wait(reason));
    }
    if let Err(error) = server.rebuild_login_rules(service_id).await {
        // Other restores need not wait for the rules, if nothing else runs. One
        // started without Temps knowing of it can be why they were refused.
        if replay_not_ended(server, service_id).await.is_none() {
            settle(db, run, Some(LOGIN_RULES_NOT_REBUILT), None).await?;
        }
        return Ok(Rebuild::Wait(format!(
            "could not rebuild the rules: {error}"
        )));
    }
    let message = match run.error_message.as_deref() {
        Some(message) => format!("{message} {REBUILT_NOTE}"),
        None => REBUILT_NOTE.to_string(),
    };
    settle(db, run, None, Some(message)).await?;
    Ok(Rebuild::Done)
}

/// Why the replay is not known to have ended. `None` when it is.
async fn replay_not_ended(server: &dyn RestoredDatabaseServer, service_id: i32) -> Option<String> {
    match server.replay_may_run(service_id).await {
        Ok(false) => None,
        Ok(true) => Some("its replay is still running".to_string()),
        Err(error) => Some(format!("could not tell whether its replay ended: {error}")),
    }
}

/// Reserve the service for `run`, under the row lock every restore and import
/// takes before it starts. Returns why it could not. The claim outlives a restart
/// of Temps, after which the next pass takes it up again.
async fn claim(db: &DatabaseConnection, run: &Model) -> Result<Option<String>, RestoreError> {
    let service_id = run.source_service_id;
    let transaction = db.begin().await?;
    external_services::Entity::find_by_id(service_id)
        .lock_exclusive()
        .one(&transaction)
        .await?
        .ok_or(RestoreError::ServiceNotFound { service_id })?;
    // Their replay removes the rules again, and rebuilds them.
    let other = match find_active_destructive_run(&transaction, service_id).await? {
        Some(active) => Some(active.id),
        None => replay_that_may_run(&transaction, service_id)
            .await?
            .filter(|claimed| *claimed != run.id),
    };
    if let Some(other) = other {
        transaction.rollback().await?;
        return Ok(Some(format!("restore run {other} is not finished")));
    }
    let claimed = Entity::update_many()
        .col_expr(Column::LoginRules, Expr::value(LOGIN_RULES_REMOVED))
        .filter(Column::Id.eq(run.id))
        .filter(Column::LoginRules.is_not_null())
        .filter(Column::Status.is_not_in(ACTIVE_RESTORE_STATUSES))
        .exec(&transaction)
        .await?;
    transaction.commit().await?;
    if claimed.rows_affected == 0 {
        return Ok(Some("its rules were rebuilt meanwhile".to_string()));
    }
    Ok(None)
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
                Err(error)
                    if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
                {
                    println!("No container runtime, skipping: {error}");
                    return None;
                }
                Err(error) => panic!("could not set up the test database: {error}"),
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
            self.wait_for_the_start(run).await;
        }

        /// Let the time pass in which the replay of `run` could still start.
        async fn wait_for_the_start(&self, run: &Model) {
            let recorded = Utc::now() - 3 * REPLAY_START_WINDOW;
            Entity::update_many()
                .col_expr(Column::UpdatedAt, Expr::value(recorded))
                .filter(Column::Id.eq(run.id))
                .exec(self.conn())
                .await
                .expect("a while ago");
        }

        /// A run that ended while the state of the rules was `rules`.
        async fn ended_with(&self, service_id: i32, rules: &[LoginRules]) -> Model {
            let run = self.start(service_id).await.expect("accepted");
            self.record(&run, rules).await;
            self.fail(&run, "It failed.").await;
            run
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

        // Docker may only now be starting the replay the old process asked for.
        let server = Server::new(Some(false));
        let report = fixture.pass(&server).await;
        assert_eq!(report.waiting.len(), 1, "{report:?}");
        assert!(server.rebuilt().is_empty());
        fixture.wait_for_the_start(&run).await;
        let refused = fixture.start(fixture.service_id).await;
        assert!(matches!(
            refused,
            Err(RestoreError::EarlierRestoreMayRun { .. })
        ));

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

    /// Asks for another in-place restore of the service at every step of the
    /// rebuild, once it was told that no replay is running.
    struct Racing<'a> {
        fixture: &'a Fixture,
        started: Mutex<Vec<Result<Model, RestoreError>>>,
    }

    #[async_trait]
    impl RestoredDatabaseServer for Racing<'_> {
        async fn replay_may_run(&self, service_id: i32) -> Result<bool, ExternalServiceError> {
            let started = self.fixture.start(service_id).await;
            self.started.lock().expect("started").push(started);
            Ok(false)
        }

        async fn rebuild_login_rules(&self, service_id: i32) -> Result<(), ExternalServiceError> {
            let started = self.fixture.start(service_id).await;
            self.started.lock().expect("started").push(started);
            Ok(())
        }
    }

    /// A restore that starts between the check and the rebuild would have its
    /// replay run while the logins are opened: it is refused until they are.
    #[tokio::test]
    async fn no_restore_starts_between_the_check_and_the_rebuild() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        for rules in [
            &[LoginRules::Removed][..],
            &[LoginRules::Removed, LoginRules::NotRebuilt],
        ] {
            let run = fixture.ended_with(fixture.service_id, rules).await;
            let server = Racing {
                fixture: &fixture,
                started: Mutex::default(),
            };
            let report = rebuild_login_rules(fixture.conn(), &server).await;
            assert_eq!(report.expect("a pass").rebuilt, [run.id], "{rules:?}");
            let started = server.started.into_inner().expect("started");
            assert_eq!(started.len(), 2, "{rules:?}");
            for result in started {
                assert!(
                    matches!(
                        result,
                        Err(RestoreError::EarlierRestoreMayRun { restore_run_id, .. })
                            if restore_run_id == run.id
                    ),
                    "{rules:?}: {result:?}"
                );
            }
            let next = fixture.start(fixture.service_id).await.expect("accepted");
            fixture.fail(&next, "Done.").await;
        }
    }

    /// The end of the newer replay is unknown, that of the older one is known:
    /// nothing is rebuilt for the older run while the newer replay may run.
    #[tokio::test]
    async fn an_older_run_waits_for_the_replay_of_a_newer_one() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        let rules = [LoginRules::Removed, LoginRules::NotRebuilt];
        let older = fixture.ended_with(fixture.service_id, &rules).await;
        let newer = fixture
            .ended_with(fixture.service_id, &[LoginRules::Removed])
            .await;
        let server = Server::new(Some(true));
        let report = fixture.pass(&server).await;
        assert_eq!(report.waiting.len(), 2, "{report:?}");
        assert!(server.rebuilt().is_empty());

        *server.running.lock().expect("running") = Some(false);
        assert_eq!(fixture.pass(&server).await.rebuilt, [newer.id]);
        assert_eq!(fixture.pass(&server).await.rebuilt, [older.id]);
    }

    /// A replay Temps has no run for (`temps backup restore` of another process)
    /// keeps the rules from being written, and other restores away.
    #[tokio::test]
    async fn a_replay_without_a_run_keeps_the_service_closed() {
        let Some(fixture) = Fixture::new().await else {
            return;
        };
        struct StartsMeanwhile(Mutex<bool>);
        #[async_trait]
        impl RestoredDatabaseServer for StartsMeanwhile {
            async fn replay_may_run(&self, _: i32) -> Result<bool, ExternalServiceError> {
                Ok(*self.0.lock().expect("running"))
            }

            async fn rebuild_login_rules(&self, id: i32) -> Result<(), ExternalServiceError> {
                *self.0.lock().expect("running") = true;
                Err(unreachable(id))
            }
        }
        let rules = [LoginRules::Removed, LoginRules::NotRebuilt];
        let run = fixture.ended_with(fixture.service_id, &rules).await;
        let server = StartsMeanwhile(Mutex::new(false));
        let report = rebuild_login_rules(fixture.conn(), &server).await;
        assert_eq!(report.expect("a pass").waiting.len(), 1);
        let left = fixture.run(run.id).await.login_rules;
        assert_eq!(left.as_deref(), Some(LOGIN_RULES_REMOVED));
        fixture
            .start(fixture.service_id)
            .await
            .expect_err("a replay is running");
    }
}
