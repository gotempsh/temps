// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Provider connections: create, look up (scoped to the caller where needed),
//! list, (de)activate and delete them.

use super::*;

impl GitProviderManager {
    /// Create a connection to a git provider for a user
    #[allow(clippy::too_many_arguments)]
    pub async fn create_connection(
        &self,
        provider_id: i32,
        user_id: i32,
        account_name: String,
        account_type: String,
        access_token: Option<String>,
        refresh_token: Option<String>,
        installation_id: Option<String>,
        metadata: Option<serde_json::Value>,
        expires_at: Option<UtcDateTime>,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        self.ensure_git_is_accepted().await?;
        self.insert_connection(
            provider_id,
            user_id,
            account_name,
            account_type,
            access_token,
            refresh_token,
            installation_id,
            metadata,
            expires_at,
        )
        .await
    }

    /// [`Self::create_connection`] of a provider this same request created.
    /// Whether git is accepted was asked for the provider; asking again could
    /// leave that one behind without a connection.
    #[allow(clippy::too_many_arguments, reason = "one argument per stored column")]
    pub(super) async fn insert_connection(
        &self,
        provider_id: i32,
        user_id: i32,
        account_name: String,
        account_type: String,
        access_token: Option<String>,
        refresh_token: Option<String>,
        installation_id: Option<String>,
        metadata: Option<serde_json::Value>,
        expires_at: Option<UtcDateTime>,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        // Encrypt tokens if provided
        let encrypted_access = if let Some(token) = access_token {
            Some(
                self.encrypt_string_in("git_provider_connections.access_token", &token)
                    .await?,
            )
        } else {
            None
        };

        let encrypted_refresh = if let Some(token) = refresh_token {
            Some(
                self.encrypt_string_in("git_provider_connections.refresh_token", &token)
                    .await?,
            )
        } else {
            None
        };

        let new_connection = git_provider_connections::ActiveModel {
            provider_id: Set(provider_id),
            user_id: Set(Some(user_id)),
            account_name: Set(account_name),
            account_type: Set(account_type),
            access_token: Set(encrypted_access),
            refresh_token: Set(encrypted_refresh),
            installation_id: Set(installation_id),
            metadata: Set(metadata),
            is_active: Set(true),
            token_expires_at: Set(expires_at),
            ..Default::default()
        };

        let connection = new_connection.insert(self.db.as_ref()).await?;

        // Probe the upstream immediately so the connection's health_status
        // reflects reality without waiting for the scheduled sweep. We never
        // let a probe failure break connection creation — an unreachable
        // provider is recorded as unhealthy with a reason and the caller gets
        // their connection row back.
        if let Err(e) = self.probe_and_record_connection_health(connection.id).await {
            tracing::warn!(
                connection_id = connection.id,
                error = %e,
                "Initial connection health probe failed to record; row stays at default status"
            );
        }

        // Re-fetch so callers see the updated health_status/last_health_check_at
        // instead of the pre-probe defaults. The connection exists by now, so
        // a failed read must not report that it was not created.
        match self.get_connection(connection.id).await {
            Ok(connection) => Ok(connection),
            Err(e) => {
                tracing::warn!(
                    connection_id = connection.id,
                    error = %e,
                    "Could not read the connection back after its health probe"
                );
                Ok(connection)
            }
        }
    }

    /// Get connections for a user
    pub async fn get_user_connections(
        &self,
    ) -> Result<Vec<git_provider_connections::Model>, GitProviderManagerError> {
        let connections = git_provider_connections::Entity::find()
            .filter(git_provider_connections::Column::IsActive.eq(true))
            .order_by_desc(git_provider_connections::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(connections)
    }

    /// Get all connections with pagination and sorting.
    ///
    /// Connections are visible to every authenticated user (single-tenant:
    /// "the team is the app" for now) rather than scoped to their creator,
    /// so teammates can share and reuse each other's git connections.
    pub async fn get_user_connections_paginated(
        &self,
        page: u64,
        per_page: u64,
        sort: &str,
        direction: &str,
    ) -> Result<(Vec<git_provider_connections::Model>, usize), GitProviderManagerError> {
        use sea_orm::QueryOrder;

        let mut query = git_provider_connections::Entity::find()
            .filter(git_provider_connections::Column::IsActive.eq(true));

        // Apply sorting - default to created_at desc
        query = match (sort, direction) {
            ("updated_at", "asc") => {
                query.order_by_asc(git_provider_connections::Column::UpdatedAt)
            }
            ("updated_at", "desc") => {
                query.order_by_desc(git_provider_connections::Column::UpdatedAt)
            }
            ("account_name", "asc") => {
                query.order_by_asc(git_provider_connections::Column::AccountName)
            }
            ("account_name", "desc") => {
                query.order_by_desc(git_provider_connections::Column::AccountName)
            }
            ("created_at", "asc") => {
                query.order_by_asc(git_provider_connections::Column::CreatedAt)
            }
            ("created_at", "desc") | (_, _) => {
                query.order_by_desc(git_provider_connections::Column::CreatedAt)
            }
        };

        // Get total count
        let total_count = query.clone().count(self.db.as_ref()).await?;

        // Apply pagination
        let offset = temps_core::config::page_offset(page, per_page);
        let connections = query
            .offset(offset)
            .limit(per_page)
            .all(self.db.as_ref())
            .await?;

        Ok((connections, total_count as usize))
    }

    /// Get a specific connection
    pub async fn get_connection(
        &self,
        connection_id: i32,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        let connection = git_provider_connections::Entity::find_by_id(connection_id)
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| {
                GitProviderManagerError::ConnectionNotFound(format!(
                    "no git connection with id {connection_id}"
                ))
            })?;

        Ok(connection)
    }

    /// Resolve a connection only when it belongs to the authenticated user.
    ///
    /// For managing a connection (reauthorizing it), which stays the owner's.
    /// Using a connection goes through [`Self::authorize`] instead.
    pub(super) async fn get_connection_for_user(
        &self,
        connection_id: i32,
        user_id: i32,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        git_provider_connections::Entity::find()
            .filter(git_provider_connections::Column::Id.eq(connection_id))
            .filter(git_provider_connections::Column::UserId.eq(user_id))
            .one(self.db.as_ref())
            .await?
            .ok_or_else(|| foreign_or_missing_connection(connection_id))
    }

    /// Get every connection for a provider, regardless of owner or active state.
    ///
    /// Deletion checks must use this rather than [`Self::get_provider_connections`]:
    /// a deactivated connection (or one owned by another user) still holds rows
    /// that block or get cascaded by a provider delete, and counting only the
    /// active ones produced errors referencing connections the caller could not
    /// see anywhere in the UI.
    pub async fn get_all_provider_connections(
        &self,
        provider_id: i32,
    ) -> Result<Vec<git_provider_connections::Model>, GitProviderManagerError> {
        let connections = git_provider_connections::Entity::find()
            .filter(git_provider_connections::Column::ProviderId.eq(provider_id))
            .order_by_desc(git_provider_connections::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(connections)
    }

    /// Get the active connections for a specific provider
    pub async fn get_provider_connections(
        &self,
        provider_id: i32,
    ) -> Result<Vec<git_provider_connections::Model>, GitProviderManagerError> {
        let connections = git_provider_connections::Entity::find()
            .filter(git_provider_connections::Column::ProviderId.eq(provider_id))
            .filter(git_provider_connections::Column::IsActive.eq(true))
            .order_by_desc(git_provider_connections::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?;

        Ok(connections)
    }

    /// Deactivate a git provider connection
    ///
    /// Returns the connection as it is now, or `None` when it already was
    /// deactivated and nothing changed.
    pub async fn deactivate_connection(
        &self,
        connection_id: i32,
    ) -> Result<Option<git_provider_connections::Model>, GitProviderManagerError> {
        // Check if connection exists
        let connection = self.get_connection(connection_id).await?;

        if !connection.is_active {
            return Ok(None); // Already deactivated
        }

        // Check if connection is in use by any projects
        let project_count = temps_entities::projects::Entity::find()
            .filter(
                temps_entities::projects::Column::GitProviderConnectionId.eq(Some(connection_id)),
            )
            .count(self.db.as_ref())
            .await?;

        if project_count > 0 {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Cannot deactivate connection {} because it is used by {} project(s)",
                connection_id, project_count
            )));
        }

        // Deactivate the connection
        self.set_connection_active(connection_id, false).await
    }

    /// Activate a git provider connection
    ///
    /// Returns the connection as it is now, or `None` when it already was
    /// active and nothing changed.
    pub async fn activate_connection(
        &self,
        connection_id: i32,
    ) -> Result<Option<git_provider_connections::Model>, GitProviderManagerError> {
        // Check if connection exists
        let connection = self.get_connection(connection_id).await?;

        if connection.is_active {
            return Ok(None); // Already activated
        }

        // Check if the provider is active
        let provider = self.get_provider(connection.provider_id).await?;
        if !provider.is_active {
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Cannot activate connection because provider {} is deactivated",
                provider.name
            )));
        }

        self.ensure_git_is_accepted().await?;
        // Activate the connection
        self.set_connection_active(connection_id, true).await
    }

    /// Switch a connection on or off. Decided by the write itself: of two
    /// requests asking for the same, only the one that switched it gets the
    /// connection back.
    async fn set_connection_active(
        &self,
        connection_id: i32,
        active: bool,
    ) -> Result<Option<git_provider_connections::Model>, GitProviderManagerError> {
        let changed = git_provider_connections::Entity::update_many()
            .set(git_provider_connections::ActiveModel {
                is_active: Set(active),
                updated_at: Set(chrono::Utc::now()),
                ..Default::default()
            })
            .filter(git_provider_connections::Column::Id.eq(connection_id))
            .filter(git_provider_connections::Column::IsActive.eq(!active))
            .exec_with_returning(self.db.as_ref())
            .await?
            .into_iter()
            .next();
        if changed.is_none() {
            // Switched by another request, or deleted: that is not a success.
            self.get_connection(connection_id).await?;
        }
        Ok(changed)
    }

    /// Permanently delete a git provider connection (hard delete) and return
    /// what it was.
    pub async fn delete_connection(
        &self,
        connection_id: i32,
    ) -> Result<git_provider_connections::Model, GitProviderManagerError> {
        // Check if connection exists
        self.get_connection(connection_id).await?;

        // Check if connection is in use by any projects. Name them — "used by 2
        // project(s)" leaves the user hunting through every project to work out
        // which ones to disconnect first.
        // Select id + name only. Loading whole project models makes the check
        // fail with an opaque "Database Error: unexpected value for Preset
        // enum" if any blocking project carries a column value this build's
        // enums don't know — and the user loses the real reason they can't
        // delete, which is the whole point of this branch.
        let projects: Vec<(i32, String)> = temps_entities::projects::Entity::find()
            .select_only()
            .column(temps_entities::projects::Column::Id)
            .column(temps_entities::projects::Column::Name)
            .filter(
                temps_entities::projects::Column::GitProviderConnectionId.eq(Some(connection_id)),
            )
            .into_tuple()
            .all(self.db.as_ref())
            .await?;

        if !projects.is_empty() {
            let project_names: Vec<String> = projects
                .iter()
                .map(|(id, name)| format!("'{}' (ID: {})", name, id))
                .collect();
            return Err(GitProviderManagerError::InvalidConfiguration(format!(
                "Cannot delete connection {} because it is used by {} project(s): {}. Change the git source of those projects (or delete them) first.",
                connection_id,
                projects.len(),
                project_names.join(", ")
            )));
        }

        // Together, or a failed delete would leave the connection without its
        // repositories.
        let txn = self.db.begin().await?;
        // Delete repositories associated with this connection
        repositories::Entity::delete_many()
            .filter(repositories::Column::GitProviderConnectionId.eq(Some(connection_id)))
            .exec(&txn)
            .await?;

        // Delete the connection
        // Another request can have deleted it first: that one reports it.
        let deleted = git_provider_connections::Entity::delete_by_id(connection_id)
            .exec_with_returning(&txn)
            .await?
            .into_iter()
            .next()
            .ok_or_else(|| {
                GitProviderManagerError::ConnectionNotFound(format!(
                    "git connection {connection_id} was already deleted"
                ))
            })?;
        txn.commit().await?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::git_provider_manager::test_support::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, MockDatabase};
    use temps_test_utils::TestDatabase;

    fn manager(db: Arc<DatabaseConnection>) -> GitProviderManager {
        GitProviderManager::new(
            db.clone(),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "git-connection-test",
            )),
            Arc::new(MockJobQueue),
            create_test_config_service(db),
            Arc::new(temps_core::NoopAuditLogger),
        )
    }

    /// The connection row and its repositories go together: when the
    /// connection cannot be deleted, its repositories stay.
    #[tokio::test]
    async fn a_connection_that_cannot_be_deleted_keeps_its_repositories() {
        let database = match TestDatabase::with_migrations().await {
            Ok(database) => database,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Docker not available, skipping test: {error}");
                return;
            }
            Err(error) => panic!("test database setup failed: {error}"),
        };
        let db = database.connection_arc();
        db.execute_unprepared(
            "INSERT INTO git_providers (id, name, provider_type, auth_method, auth_config, is_active, is_default, created_at, updated_at)
                VALUES (7101, 'Example GitLab', 'gitlab', 'pat', '{}', true, false, now(), now());
             INSERT INTO git_provider_connections (id, provider_id, account_name, account_type, is_active, is_expired, created_at, updated_at)
                VALUES (7201, 7101, 'example-account', 'User', true, false, now(), now());
             INSERT INTO repositories (git_provider_connection_id, owner, name, full_name, private, fork, created_at, updated_at, pushed_at, size, stargazers_count, watchers_count, default_branch, open_issues_count, topics, repo_object)
                VALUES (7201, 'example-account', 'site', 'example-account/site', false, false, now(), now(), now(), 0, 0, 0, 'main', 0, '[]', '{}');
             CREATE FUNCTION refuse_delete() RETURNS trigger LANGUAGE plpgsql AS
                $$ BEGIN RAISE EXCEPTION 'the connection cannot be deleted'; END $$;
             CREATE TRIGGER refuse_delete BEFORE DELETE ON git_provider_connections
                FOR EACH ROW EXECUTE FUNCTION refuse_delete();",
        )
        .await
        .unwrap();

        let error = manager(db.clone())
            .delete_connection(7201)
            .await
            .unwrap_err();
        assert!(
            matches!(error, GitProviderManagerError::DatabaseError(_)),
            "{error:?}"
        );
        let kept = repositories::Entity::find().count(db.as_ref()).await;
        assert_eq!(kept.unwrap(), 1);
    }

    /// Deleted between the read and the write that switches it: not a success.
    #[tokio::test]
    async fn activating_a_connection_deleted_in_the_meantime_is_not_found() {
        let mut connection = connection_fixture(11, Some(5));
        connection.is_active = false;
        // Read with its provider, then neither updated nor found again.
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![connection]])
            .append_query_results([vec![github_provider_fixture()]])
            .append_query_results([Vec::<git_provider_connections::Model>::new(), vec![]])
            .into_connection();
        let error = manager(Arc::new(db))
            .activate_connection(11)
            .await
            .unwrap_err();
        assert!(
            matches!(error, GitProviderManagerError::ConnectionNotFound(_)),
            "{error:?}"
        );
    }
}
