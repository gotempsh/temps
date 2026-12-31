// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Asking whether this server accepts source code from git at all, and what
//! deploying a repository asks of it.

use temps_core::{WorkloadSource, WorkloadSourceError};
use temps_entities::projects;

use super::GitProviderManager;

/// Where a git deployment of `project` comes from, for a request that can
/// still be refused. The deployment's planned jobs decide.
pub fn sources_of_git_deployment(project: &projects::Model) -> Vec<WorkloadSource> {
    sources_of_git(temps_presets::builds_an_image(
        project.preset,
        project.preset_config.as_ref(),
    ))
}

/// Where a deployment from git comes from, when it `builds` an image or not.
pub fn sources_of_git(builds: bool) -> Vec<WorkloadSource> {
    let mut sources = vec![WorkloadSource::Git];
    if builds {
        sources.push(WorkloadSource::SourceBuild);
    }
    sources
}

impl GitProviderManager {
    /// Refuses when a plugin accepts nothing from git. Asked by
    /// everything that adds a provider or a connection, or turns one back on.
    /// Existing ones stay readable and can be removed.
    pub(crate) async fn ensure_git_is_accepted(&self) -> Result<(), WorkloadSourceError> {
        self.workload_sources
            .check_for_server(&[WorkloadSource::Git])
            .await
    }

    /// For what turns `connection` on again as it stores a credential: that
    /// is connecting a repository host once more. Renewing the credential of
    /// one that is in use is not.
    pub(crate) async fn ensure_may_become_active(
        &self,
        connection: &temps_entities::git_provider_connections::Model,
    ) -> Result<(), WorkloadSourceError> {
        if connection.is_active {
            return Ok(());
        }
        self.ensure_git_is_accepted().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{GateDecision, WorkloadSourceScope, WorkloadSources};

    use super::super::test_support::{
        connection_fixture, create_test_config_service, github_provider_fixture, MockJobQueue,
    };
    use super::super::GitProviderManagerError;
    use super::*;
    use crate::services::git_provider::{AuthMethod, GitProviderType};

    fn refused<T: std::fmt::Debug>(outcome: Result<T, GitProviderManagerError>) {
        assert!(
            matches!(outcome, Err(GitProviderManagerError::SourceRefused(_))),
            "{outcome:?}"
        );
    }

    /// Nothing is written, as the database of this test answers only the reads,
    /// and no token is sent to a git host first.
    #[tokio::test]
    async fn no_provider_or_connection_is_added_while_git_is_refused() {
        let mut inactive_provider = github_provider_fixture();
        inactive_provider.is_active = false;
        let mut inactive_connection = connection_fixture(11, Some(5));
        inactive_connection.is_active = false;
        let mut oauth_provider = github_provider_fixture();
        oauth_provider.auth_method = "oauth".to_string();
        oauth_provider.auth_config =
            serde_json::json!({"client_id": "example-client", "client_secret": "example-secret"});
        let state = temps_entities::oauth_states::Model {
            id: 1,
            state: "test-state".to_string(),
            user_id: 5,
            provider_id: oauth_provider.id,
            connection_id: Some(11),
            callback_base_url: Some("https://console.example.com/api".to_string()),
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(15),
        };
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[inactive_provider]])
                .append_query_results([[inactive_connection.clone()]])
                .append_query_results([[github_provider_fixture()]])
                // A new token for a connection that is off.
                .append_query_results([[inactive_connection.clone()]])
                // Starting to authorize it again.
                .append_query_results([[inactive_connection.clone()]])
                .append_query_results([[oauth_provider.clone()]])
                // Coming back from the git host.
                .append_query_results([[state]])
                .append_query_results([[inactive_connection]])
                .append_query_results([[oauth_provider]])
                .into_connection(),
        );
        let manager = GitProviderManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password("test")),
            Arc::new(MockJobQueue),
            create_test_config_service(db),
            Arc::new(temps_core::NoopAuditLogger),
        )
        .with_workload_sources(WorkloadSources::gated_by(Arc::new(
            |_: WorkloadSourceScope, _: &[WorkloadSource]| GateDecision::Block {
                reason: "Git is off".to_string(),
            },
        )));

        let mut host = mockito::Server::new_async().await;
        let asked = host
            .mock("GET", mockito::Matcher::Any)
            .expect(0)
            .create_async()
            .await;
        refused(
            manager
                .create_gitea_pat_provider(
                    "Example".to_string(),
                    "synthetic-token".to_string(),
                    5,
                    host.url(),
                )
                .await,
        );
        asked.assert_async().await;
        refused(
            manager
                .create_provider(
                    "Example".to_string(),
                    GitProviderType::GitHub,
                    AuthMethod::PersonalAccessToken {
                        token: "synthetic-token".to_string(),
                    },
                    None,
                    None,
                    None,
                    false,
                )
                .await,
        );
        refused(
            manager
                .create_connection(
                    7,
                    5,
                    "example-account".to_string(),
                    "User".to_string(),
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .await,
        );
        refused(manager.activate_provider(7).await);
        refused(manager.activate_connection(11).await);
        // Both store a credential and turn the connection on.
        refused(
            manager
                .check_replacement_token(5, 11, "synthetic-token".to_string(), None)
                .await
                .map(|_| ()),
        );
        refused(manager.start_connection_reauthorization(11, 5).await);
        refused(
            manager
                .complete_connection_reauthorization(
                    "reauthorize.test-state",
                    "example-code".to_string(),
                    5,
                )
                .await,
        );
        // Renewing the credential of a connection in use adds nothing.
        manager
            .ensure_may_become_active(&connection_fixture(11, Some(5)))
            .await
            .expect("it is on already");
    }

    /// One request creates a provider with its connection. Git being turned
    /// off in between must not leave the provider without one: whether git is
    /// accepted is settled when the provider is written.
    #[tokio::test]
    async fn a_provider_is_not_left_without_its_connection() {
        use sea_orm::EntityTrait;
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker unavailable; skipping: {error}");
                return;
            }
            Err(error) => panic!("failed to prepare test database: {error}"),
        };
        let db = test_db.connection_arc();
        sea_orm::ConnectionTrait::execute_unprepared(
            db.as_ref(),
            "INSERT INTO users (id, name, email, created_at, updated_at)
             VALUES (7001, 'Example user', 'provider@example.test', now(), now())",
        )
        .await
        .expect("a user");
        let (providers, connections) = (
            temps_entities::git_providers::Entity::find,
            temps_entities::git_provider_connections::Entity::find,
        );
        let before = providers().all(db.as_ref()).await.expect("read").len();
        let manager = |answers: usize| {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            GitProviderManager::new(
                db.clone(),
                Arc::new(temps_core::EncryptionService::new_from_password("test")),
                Arc::new(MockJobQueue),
                create_test_config_service(db.clone()),
                Arc::new(temps_core::NoopAuditLogger),
            )
            .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                move |_: WorkloadSourceScope, _: &[WorkloadSource]| {
                    if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < answers {
                        GateDecision::Allow
                    } else {
                        GateDecision::Block {
                            reason: "Git is off".to_string(),
                        }
                    }
                },
            )))
        };
        // However often it is asked before git is turned off.
        for accepted in 0..4 {
            let outcome = manager(accepted)
                .create_generic_provider(
                    format!("Example {accepted}"),
                    "https://git.example.com/team/app.git".to_string(),
                    String::new(),
                    None,
                    None,
                    7001,
                )
                .await;
            let created = providers().all(db.as_ref()).await.expect("read").len() - before;
            let connected = connections().all(db.as_ref()).await.expect("read").len();
            assert_eq!(created, connected, "after {accepted} answers: {outcome:?}");
        }
        assert!(
            !connections()
                .all(db.as_ref())
                .await
                .expect("read")
                .is_empty(),
            "one was accepted"
        );
    }

    /// At startup the credentials found on this machine are left where they
    /// are. The database of this test answers nothing, so looking for whom to
    /// import them would fail.
    #[tokio::test]
    async fn no_credentials_of_the_host_are_imported_while_git_is_refused() {
        let db = Arc::new(MockDatabase::new(DatabaseBackend::Postgres).into_connection());
        let encryption = Arc::new(temps_core::EncryptionService::new_from_password("test"));
        let manager = GitProviderManager::new(
            db.clone(),
            encryption.clone(),
            Arc::new(MockJobQueue),
            create_test_config_service(db.clone()),
            Arc::new(temps_core::NoopAuditLogger),
        )
        .with_workload_sources(WorkloadSources::gated_by(Arc::new(
            |_: WorkloadSourceScope, _: &[WorkloadSource]| GateDecision::Block {
                reason: "Git is off".to_string(),
            },
        )));
        crate::services::host_import::import_host_credentials(db, encryption, Arc::new(manager))
            .await
            .expect("skipped before anything is read");
    }
}
