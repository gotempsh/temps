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
    let mut sources = vec![WorkloadSource::Git];
    if temps_presets::builds_an_image(project.preset, project.preset_config.as_ref()) {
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
        let db = Arc::new(
            MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([[inactive_provider]])
                .append_query_results([[inactive_connection]])
                .append_query_results([[github_provider_fixture()]])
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
    }
}
