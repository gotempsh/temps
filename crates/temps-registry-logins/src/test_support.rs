// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_config::{ConfigService, ServerConfig};
use temps_core::EncryptionService;
use temps_entities::{preset::Preset, projects};
use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

use crate::check::{CheckResult, LoginChecker, LoginToCheck};
use crate::services::{NewRegistryLogin, RegistryLoginService};

/// The database of a server that has started with [`encryption`]. `None` only
/// when there is no Docker to run one in. A migration that fails is a failure.
pub(crate) async fn database() -> Option<TestDatabase> {
    let database = database_before_the_first_start().await?;
    start_with(&database, encryption()).await;
    Some(database)
}

/// What a start does with its key before any plugin runs.
pub(crate) async fn start_with(database: &TestDatabase, encryption: Arc<EncryptionService>) {
    let provider = Arc::new(encryption.local_key_provider());
    temps_config::data_keys::DataKeys::new(database.connection_arc(), encryption, provider)
        .ensure_derivation_key()
        .await
        .expect("the server starts with any key");
}

pub(crate) async fn database_before_the_first_start() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
            println!("Docker is not available, skipping: {error}");
            None
        }
        Err(error) => panic!("the test database could not be set up: {error}"),
    }
}

pub(crate) fn config(db: Arc<DatabaseConnection>) -> Arc<ConfigService> {
    let config = ServerConfig::new(
        "127.0.0.1:0".to_string(),
        "postgresql://test@localhost/test".to_string(),
        None,
        None,
    )
    .unwrap();
    Arc::new(ConfigService::new(Arc::new(config), db))
}

pub(crate) fn encryption() -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(&"0".repeat(64)).unwrap())
}

pub(crate) fn logins(db: Arc<DatabaseConnection>) -> Arc<RegistryLoginService> {
    logins_with(db, encryption())
}

pub(crate) fn logins_with(
    db: Arc<DatabaseConnection>,
    encryption: Arc<EncryptionService>,
) -> Arc<RegistryLoginService> {
    Arc::new(RegistryLoginService::new(
        db.clone(),
        encryption,
        config(db),
    ))
}

pub(crate) fn new_login(registry: &str, project_ids: Option<Vec<i32>>) -> NewRegistryLogin {
    NewRegistryLogin {
        name: None,
        registry: registry.to_string(),
        username: "robot".to_string(),
        password: "s3cret-one".into(),
        project_ids,
        expires_at: None,
        enabled: true,
    }
}

pub(crate) async fn project(db: &DatabaseConnection, slug: &str) -> i32 {
    projects::ActiveModel {
        name: Set(slug.to_string()),
        slug: Set(slug.to_string()),
        repo_name: Set("app".to_string()),
        repo_owner: Set("example".to_string()),
        directory: Set("/".to_string()),
        main_branch: Set("main".to_string()),
        preset: Set(Preset::Dockerfile),
        ..Default::default()
    }
    .insert(db)
    .await
    .unwrap()
    .id
}

/// Gives the answers it was made with, one per check, and keeps what it was
/// asked.
pub(crate) struct ScriptedChecker {
    answers: Mutex<Vec<CheckResult>>,
    pub(crate) asked: Mutex<Vec<(String, String)>>,
}

impl ScriptedChecker {
    pub(crate) fn new(mut answers: Vec<CheckResult>) -> Arc<Self> {
        answers.reverse();
        Arc::new(Self {
            answers: Mutex::new(answers),
            asked: Mutex::default(),
        })
    }
}

#[async_trait]
impl LoginChecker for ScriptedChecker {
    async fn check(&self, login: LoginToCheck<'_>) -> CheckResult {
        self.asked
            .lock()
            .unwrap()
            .push((login.registry.to_string(), login.password.to_string()));
        self.answers.lock().unwrap().pop().unwrap()
    }
}
