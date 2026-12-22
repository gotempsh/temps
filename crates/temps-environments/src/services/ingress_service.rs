// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An environment's ingress settings and `TempsLogin` grants (ADR-055 §11).
//!
//! - **Mode** (`environments.ingress_mode`): which evaluator decides the
//!   environment's requests at the proxy (`legacy`, `shadow`, `enforce`).
//! - **Require login**: a stored `TempsLogin` policy on the environment's
//!   endpoint. Everything else the endpoint enforces is derived from the
//!   environment's existing settings when the proxy builds its route
//!   snapshot, so it is not stored here.
//! - **Login grants**: one `ingress_login_grants` row per sign-in, so a grant
//!   can be revoked before it expires. A grant is only recorded while the
//!   console session asking for it is alive, checked under a row lock in the
//!   transaction that inserts it (see [`IngressService::insert_login_grant`]).

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::LockType;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder,
    QuerySelect, Set, TransactionTrait,
};
use temps_entities::ingress_access_policies::StoredPolicy;
use temps_entities::ingress_mode::{IngressMode, SandboxPreviewAccess};
use temps_entities::{
    environments, ingress_access_policies, ingress_endpoints, ingress_login_grants, sandboxes,
    sessions, users,
};
use temps_workload_ingress::{AccessPolicy, ProductKind};
use thiserror::Error;

/// The permission a `TempsLogin` on an environment asks for: seeing the
/// project in the console is what opening its environments requires.
pub const ENVIRONMENT_LOGIN_PERMISSION: &str = "projects:read";

#[derive(Debug, Error)]
pub enum IngressError {
    #[error("Environment {environment_id} not found in project {project_id}")]
    EnvironmentNotFound {
        project_id: i32,
        environment_id: i32,
    },

    #[error("Environment {environment_id} not found")]
    EnvironmentIdNotFound { environment_id: i32 },

    #[error(
        "Environment {environment_id} has no ingress endpoint; it is created with the environment, so the migration that adds ingress endpoints has not run"
    )]
    EndpointMissing { environment_id: i32 },

    #[error("Environment {environment_id} does not require a Temps login")]
    NotLoginProtected { environment_id: i32 },

    #[error("Ingress {operation} for environment {environment_id} failed: {source}")]
    Database {
        environment_id: i32,
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error("Sandbox {sandbox_id} not found or destroyed")]
    SandboxNotFound { sandbox_id: i32 },

    #[error(
        "Sandbox {public_id} does not ask for a Temps login: its preview access is '{access}'"
    )]
    SandboxNotLoginProtected {
        public_id: String,
        access: &'static str,
    },

    #[error("Ingress {operation} for sandbox {sandbox_id} failed: {source}")]
    SandboxDatabase {
        sandbox_id: i32,
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error("Sandbox {public_id} not found or destroyed")]
    SandboxPublicIdNotFound { public_id: String },

    #[error("Ingress {operation} for sandbox {public_id} failed: {source}")]
    SandboxPublicIdDatabase {
        public_id: String,
        operation: &'static str,
        #[source]
        source: DbErr,
    },

    #[error(
        "Console session {session_id} of user {user_id} has ended; sign in to Temps again to open this site"
    )]
    SessionEnded { user_id: i32, session_id: i32 },
}

/// The console session a login grant is issued from. Ending that session
/// (sign-out, revocation, a deleted user) ends the grant, whichever commits
/// first: see [`IngressService::insert_login_grant`]. A session that runs out
/// on its own revokes nothing, and the grant lasts until its own expiry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantSession {
    pub user_id: i32,
    pub session_id: i32,
}

impl GrantSession {
    fn ended(self) -> IngressError {
        IngressError::SessionEnded {
            user_id: self.user_id,
            session_id: self.session_id,
        }
    }
}

/// What a Temps-login grant for a sandbox preview is checked against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxLoginTarget {
    pub sandbox_id: i32,
    pub public_id: String,
    pub owner_user_id: Option<i32>,
    pub project_id: Option<i32>,
    /// The project whose explicit team grants may open this sandbox to users
    /// other than its creator (a project workspace), or `None`.
    pub shared_through_project: Option<i32>,
}

impl SandboxLoginTarget {
    /// The first DNS label every preview host of this sandbox starts with:
    /// `ws-<hex>-` (followed by the port).
    pub fn preview_label_prefix(&self) -> String {
        let hex = self
            .public_id
            .strip_prefix("sbx_")
            .unwrap_or(&self.public_id);
        format!("ws-{hex}-")
    }

    /// Whether `host` is one of this sandbox's preview hosts:
    /// `ws-<hex>-<port>.<preview domain>`.
    pub fn owns_preview_host(&self, host: &str) -> bool {
        let Some((label, rest)) = host.split_once('.') else {
            return false;
        };
        let prefix = self.preview_label_prefix();
        !rest.is_empty()
            && label
                .strip_prefix(&prefix)
                .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// An environment's ingress settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressSettings {
    pub project_id: i32,
    pub environment_id: i32,
    pub endpoint_id: i64,
    pub mode: IngressMode,
    /// The permission a stored `TempsLogin` asks for; `None` when the
    /// environment does not require a Temps login.
    pub login_permission: Option<String>,
}

impl IngressSettings {
    /// Whether the proxy asks visitors to sign in right now: a stored
    /// login only takes effect once the compiled endpoint decides.
    pub fn login_enforced(&self) -> bool {
        self.mode == IngressMode::Enforce && self.login_permission.is_some()
    }
}

/// What an update changes; `None` leaves a setting as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngressSettingsUpdate {
    pub mode: Option<IngressMode>,
    pub require_login: Option<bool>,
}

/// A recorded `TempsLogin` grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedLoginGrant {
    pub grant_id: i64,
    pub expires_at: DateTime<Utc>,
}

pub struct IngressService {
    db: Arc<DatabaseConnection>,
}

impl IngressService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    fn db_error(
        environment_id: i32,
        operation: &'static str,
    ) -> impl FnOnce(DbErr) -> IngressError {
        move |source| IngressError::Database {
            environment_id,
            operation,
            source,
        }
    }

    pub async fn get_settings(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<IngressSettings, IngressError> {
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(Self::db_error(environment_id, "settings lookup"))?
            .ok_or(IngressError::EnvironmentNotFound {
                project_id,
                environment_id,
            })?;
        self.settings_for(self.db.as_ref(), &environment).await
    }

    /// The settings of a live environment found by id alone, for a login
    /// request that names only the environment.
    pub async fn get_settings_by_environment(
        &self,
        environment_id: i32,
    ) -> Result<IngressSettings, IngressError> {
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.db.as_ref())
            .await
            .map_err(Self::db_error(environment_id, "settings lookup"))?
            .ok_or(IngressError::EnvironmentIdNotFound { environment_id })?;
        self.settings_for(self.db.as_ref(), &environment).await
    }

    async fn settings_for<C: sea_orm::ConnectionTrait>(
        &self,
        db: &C,
        environment: &environments::Model,
    ) -> Result<IngressSettings, IngressError> {
        let environment_id = environment.id;
        let endpoint = Self::endpoint(db, environment_id).await?;
        let policies = ingress_access_policies::Entity::find()
            .filter(ingress_access_policies::Column::EndpointId.eq(endpoint.id))
            .order_by_asc(ingress_access_policies::Column::Position)
            .all(db)
            .await
            .map_err(Self::db_error(environment_id, "policy lookup"))?;
        let login_permission = policies.into_iter().find_map(|row| match row.policy.0 {
            AccessPolicy::TempsLogin { permission } => Some(permission),
            _ => None,
        });
        Ok(IngressSettings {
            project_id: environment.project_id,
            environment_id,
            endpoint_id: endpoint.id,
            mode: environment.ingress_mode,
            login_permission,
        })
    }

    async fn endpoint<C: sea_orm::ConnectionTrait>(
        db: &C,
        environment_id: i32,
    ) -> Result<ingress_endpoints::Model, IngressError> {
        ingress_endpoints::Entity::find()
            .filter(ingress_endpoints::Column::EnvironmentId.eq(environment_id))
            .filter(ingress_endpoints::Column::PathPrefix.is_null())
            .one(db)
            .await
            .map_err(Self::db_error(environment_id, "endpoint lookup"))?
            .ok_or(IngressError::EndpointMissing { environment_id })
    }

    /// Applies `update` in one transaction, so the proxy's next snapshot
    /// sees the mode and the login together.
    pub async fn update_settings(
        &self,
        project_id: i32,
        environment_id: i32,
        update: IngressSettingsUpdate,
        user_id: Option<i32>,
    ) -> Result<IngressSettings, IngressError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(Self::db_error(environment_id, "settings transaction"))?;
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(&txn)
            .await
            .map_err(Self::db_error(environment_id, "settings lookup"))?
            .ok_or(IngressError::EnvironmentNotFound {
                project_id,
                environment_id,
            })?;

        let environment = match update.mode {
            Some(mode) if mode != environment.ingress_mode => {
                let mut active: environments::ActiveModel = environment.into();
                active.ingress_mode = Set(mode);
                active.updated_at = Set(Utc::now());
                active
                    .update(&txn)
                    .await
                    .map_err(Self::db_error(environment_id, "mode update"))?
            }
            _ => environment,
        };

        if let Some(require_login) = update.require_login {
            let endpoint = Self::endpoint(&txn, environment_id).await?;
            let policies = ingress_access_policies::Entity::find()
                .filter(ingress_access_policies::Column::EndpointId.eq(endpoint.id))
                .order_by_asc(ingress_access_policies::Column::Position)
                .all(&txn)
                .await
                .map_err(Self::db_error(environment_id, "policy lookup"))?;
            let has_login = policies
                .iter()
                .any(|row| matches!(row.policy.0, AccessPolicy::TempsLogin { .. }));
            if require_login && !has_login {
                let position = policies
                    .iter()
                    .map(|row| row.position + 1)
                    .max()
                    .unwrap_or(0);
                ingress_access_policies::ActiveModel {
                    endpoint_id: Set(endpoint.id),
                    position: Set(position),
                    policy: Set(StoredPolicy(AccessPolicy::TempsLogin {
                        permission: ENVIRONMENT_LOGIN_PERMISSION.to_string(),
                    })),
                    created_by: Set(user_id),
                    ..Default::default()
                }
                .insert(&txn)
                .await
                .map_err(Self::db_error(environment_id, "login policy insert"))?;
            } else if !require_login && has_login {
                let ids: Vec<i64> = policies
                    .iter()
                    .filter(|row| matches!(row.policy.0, AccessPolicy::TempsLogin { .. }))
                    .map(|row| row.id)
                    .collect();
                ingress_access_policies::Entity::delete_many()
                    .filter(ingress_access_policies::Column::Id.is_in(ids))
                    .exec(&txn)
                    .await
                    .map_err(Self::db_error(environment_id, "login policy delete"))?;
            }
        }

        let settings = self.settings_for(&txn, &environment).await?;
        txn.commit()
            .await
            .map_err(Self::db_error(environment_id, "settings commit"))?;
        Ok(settings)
    }

    /// Records a grant for the session's user to open `host` of the
    /// environment. `expires_at` is when the last session cookie it can buy
    /// expires. [`IngressError::SessionEnded`] when the session is over.
    pub async fn record_login_grant(
        &self,
        session: GrantSession,
        environment_id: i32,
        host: &str,
        permission: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<IssuedLoginGrant, IngressError> {
        self.insert_login_grant(
            session,
            ProductKind::Environment,
            i64::from(environment_id),
            host,
            permission,
            expires_at,
        )
        .await
        .map_err(Self::db_error(environment_id, "login grant insert"))?
        .ok_or_else(|| session.ended())
    }

    /// A live sandbox whose preview asks for a Temps login, for a login
    /// request that names it. Destroyed sandboxes are not found; a sandbox
    /// in another access mode is [`IngressError::SandboxNotLoginProtected`].
    pub async fn sandbox_login_target(
        &self,
        sandbox_id: i32,
    ) -> Result<SandboxLoginTarget, IngressError> {
        let sandbox = sandboxes::Entity::find_by_id(sandbox_id)
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .one(self.db.as_ref())
            .await
            .map_err(|source| IngressError::SandboxDatabase {
                sandbox_id,
                operation: "sandbox lookup",
                source,
            })?
            .ok_or(IngressError::SandboxNotFound { sandbox_id })?;
        Self::login_target_of(sandbox)
    }

    /// [`Self::sandbox_login_target`] by the sandbox's public id
    /// (`sbx_<hex>`), for the console, which only knows that one.
    pub async fn sandbox_login_target_by_public_id(
        &self,
        public_id: &str,
    ) -> Result<SandboxLoginTarget, IngressError> {
        let sandbox = sandboxes::Entity::find()
            .filter(sandboxes::Column::PublicId.eq(public_id))
            .filter(sandboxes::Column::Status.ne("destroyed"))
            .one(self.db.as_ref())
            .await
            .map_err(|source| IngressError::SandboxPublicIdDatabase {
                public_id: public_id.to_string(),
                operation: "sandbox lookup",
                source,
            })?
            .ok_or_else(|| IngressError::SandboxPublicIdNotFound {
                public_id: public_id.to_string(),
            })?;
        Self::login_target_of(sandbox)
    }

    fn login_target_of(sandbox: sandboxes::Model) -> Result<SandboxLoginTarget, IngressError> {
        if sandbox.preview_access != SandboxPreviewAccess::TempsLogin {
            return Err(IngressError::SandboxNotLoginProtected {
                public_id: sandbox.public_id,
                access: sandbox.preview_access.as_str(),
            });
        }
        Ok(SandboxLoginTarget {
            shared_through_project: sandbox.project_shared_workspace(),
            sandbox_id: sandbox.id,
            public_id: sandbox.public_id,
            owner_user_id: sandbox.user_id,
            project_id: sandbox.project_id,
        })
    }

    /// Records a grant for the session's user to open `host`, a preview host
    /// of the sandbox. [`IngressError::SessionEnded`] when the session is
    /// over.
    pub async fn record_sandbox_login_grant(
        &self,
        session: GrantSession,
        sandbox_id: i32,
        host: &str,
        permission: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<IssuedLoginGrant, IngressError> {
        self.insert_login_grant(
            session,
            ProductKind::Sandbox,
            i64::from(sandbox_id),
            host,
            permission,
            expires_at,
        )
        .await
        .map_err(|source| IngressError::SandboxDatabase {
            sandbox_id,
            operation: "login grant insert",
            source,
        })?
        .ok_or_else(|| session.ended())
    }

    /// Inserts the grant if `session` is still alive; `None` when it ended.
    ///
    /// Whatever ends a session deletes its row, or soft-deletes the user,
    /// and then revokes the user's grants, in one transaction. The request
    /// was authenticated before this one started, so the session is checked
    /// again here with both rows locked until the insert commits:
    ///
    /// - the session ends first: the locks wait for that transaction, the
    ///   row is gone when they return, and nothing is inserted;
    /// - the grant commits first: ending the session waits for the lock, so
    ///   its revocation runs afterwards and sees the grant.
    ///
    /// `FOR KEY SHARE` conflicts with deleting the session and with the
    /// `FOR UPDATE` that deleting a user takes, not with a step-up or a
    /// concurrent grant. The user is locked first, as in every transaction
    /// that takes both.
    async fn insert_login_grant(
        &self,
        session: GrantSession,
        owner_kind: ProductKind,
        owner_id: i64,
        host: &str,
        permission: &str,
        expires_at: DateTime<Utc>,
    ) -> Result<Option<IssuedLoginGrant>, DbErr> {
        let GrantSession {
            user_id,
            session_id,
        } = session;
        let txn = self.db.begin().await?;
        let user = users::Entity::find_by_id(user_id)
            .filter(users::Column::DeletedAt.is_null())
            .lock(LockType::KeyShare)
            .one(&txn)
            .await?;
        if user.is_none() {
            return Ok(None);
        }
        let live = sessions::Entity::find_by_id(session_id)
            .filter(sessions::Column::UserId.eq(user_id))
            .filter(sessions::Column::MfaPending.eq(false))
            .filter(sessions::Column::ExpiresAt.gt(Utc::now()))
            .lock(LockType::KeyShare)
            .one(&txn)
            .await?;
        if live.is_none() {
            return Ok(None);
        }
        let row = ingress_login_grants::ActiveModel {
            user_id: Set(user_id),
            owner_kind: Set(owner_kind.as_str().to_string()),
            owner_id: Set(owner_id),
            host: Set(host.to_ascii_lowercase()),
            permission: Set(permission.to_string()),
            expires_at: Set(expires_at),
            ..Default::default()
        }
        .insert(&txn)
        .await?;
        txn.commit().await?;
        Ok(Some(IssuedLoginGrant {
            grant_id: row.id,
            expires_at: row.expires_at,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, MockDatabase, Statement};
    use temps_entities::{preset::Preset, projects, upstream_config::UpstreamList, users};
    use temps_test_utils::{is_container_runtime_unavailable, TestDatabase};

    #[tokio::test]
    async fn a_missing_environment_is_reported_with_its_ids() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<environments::Model>::new()])
            .into_connection();
        let service = IngressService::new(Arc::new(db));
        let error = service.get_settings(3, 9).await.unwrap_err();
        assert!(matches!(
            error,
            IngressError::EnvironmentNotFound {
                project_id: 3,
                environment_id: 9
            }
        ));
        assert_eq!(error.to_string(), "Environment 9 not found in project 3");
    }

    #[tokio::test]
    async fn a_database_failure_names_the_environment_and_operation() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let service = IngressService::new(Arc::new(db));
        let error = service.get_settings_by_environment(4).await.unwrap_err();
        assert!(matches!(
            error,
            IngressError::Database {
                environment_id: 4,
                operation: "settings lookup",
                ..
            }
        ));
    }

    fn sandbox_row(access: SandboxPreviewAccess) -> sandboxes::Model {
        let now = Utc::now();
        sandboxes::Model {
            id: 11,
            public_id: "sbx_0123456789abcdef".into(),
            user_id: Some(4),
            agent_run_id: None,
            name: "sbx-11".into(),
            status: "running".into(),
            lifecycle: "ephemeral".into(),
            project_id: Some(3),
            source_repo_url: None,
            image: None,
            work_dir: "/workspace".into(),
            timeout_secs: 600,
            metadata: None,
            backend: None,
            node_id: None,
            created_at: now,
            last_activity_at: now,
            expires_at: now,
            preview_password_hash: None,
            preview_password_hint: None,
            preview_access: access,
            preview_allowed_cidrs: Vec::new(),
            public_access: Default::default(),
            egress_policy: Default::default(),
            egress_recording: false,
        }
    }

    #[tokio::test]
    async fn a_temps_login_sandbox_is_a_login_target() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sandbox_row(SandboxPreviewAccess::TempsLogin)]])
            .into_connection();
        let service = IngressService::new(Arc::new(db));
        let target = service.sandbox_login_target(11).await.unwrap();
        assert_eq!(
            target,
            SandboxLoginTarget {
                sandbox_id: 11,
                public_id: "sbx_0123456789abcdef".into(),
                owner_user_id: Some(4),
                project_id: Some(3),
                shared_through_project: None,
            }
        );
    }

    #[tokio::test]
    async fn sandboxes_in_other_modes_or_missing_get_no_login_grant() {
        for access in [SandboxPreviewAccess::Public, SandboxPreviewAccess::Password] {
            let db = MockDatabase::new(DatabaseBackend::Postgres)
                .append_query_results([vec![sandbox_row(access)]])
                .into_connection();
            let error = IngressService::new(Arc::new(db))
                .sandbox_login_target(11)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Sandbox sbx_0123456789abcdef does not ask for a Temps login: its preview access is '{}'",
                    access.as_str()
                )
            );
        }
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([Vec::<sandboxes::Model>::new()])
            .into_connection();
        let error = IngressService::new(Arc::new(db))
            .sandbox_login_target(12)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            IngressError::SandboxNotFound { sandbox_id: 12 }
        ));
    }

    #[tokio::test]
    async fn a_login_target_is_found_by_public_id_with_the_same_checks() {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![sandbox_row(SandboxPreviewAccess::TempsLogin)]])
            .append_query_results([vec![sandbox_row(SandboxPreviewAccess::Public)]])
            .append_query_results([Vec::<sandboxes::Model>::new()])
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let service = IngressService::new(Arc::new(db));
        let target = service
            .sandbox_login_target_by_public_id("sbx_0123456789abcdef")
            .await
            .unwrap();
        assert_eq!(target.sandbox_id, 11);
        assert_eq!(target.owner_user_id, Some(4));
        assert!(matches!(
            service
                .sandbox_login_target_by_public_id("sbx_0123456789abcdef")
                .await
                .unwrap_err(),
            IngressError::SandboxNotLoginProtected {
                access: "public",
                ..
            }
        ));
        let missing = service
            .sandbox_login_target_by_public_id("sbx_ffffffffffffffff")
            .await
            .unwrap_err();
        assert_eq!(
            missing.to_string(),
            "Sandbox sbx_ffffffffffffffff not found or destroyed"
        );
        let failed = service
            .sandbox_login_target_by_public_id("sbx_ffffffffffffffff")
            .await
            .unwrap_err();
        assert!(matches!(
            &failed,
            IngressError::SandboxPublicIdDatabase {
                public_id,
                operation: "sandbox lookup",
                ..
            } if public_id == "sbx_ffffffffffffffff"
        ));
    }

    #[test]
    fn a_sandbox_owns_only_its_own_preview_hosts() {
        let target = SandboxLoginTarget {
            sandbox_id: 11,
            public_id: "sbx_0123456789abcdef".into(),
            owner_user_id: Some(4),
            project_id: None,
            shared_through_project: None,
        };
        assert!(target.owns_preview_host("ws-0123456789abcdef-3000.preview.example.test"));
        for host in [
            "ws-0123456789abcdee-3000.preview.example.test",
            "ws-0123456789abcdef-.preview.example.test",
            "ws-0123456789abcdef-30x0.preview.example.test",
            "ws-0123456789abcdef-3000",
            "app.example.test",
        ] {
            assert!(!target.owns_preview_host(host), "{host}");
        }
    }

    async fn test_database() -> Option<TestDatabase> {
        match TestDatabase::with_migrations().await {
            Ok(database) => Some(database),
            Err(error) if is_container_runtime_unavailable(&error.to_string()) => {
                eprintln!("Docker unavailable, skipping ingress service test: {error:#}");
                None
            }
            Err(error) => panic!("ingress service test database setup failed: {error:#}"),
        }
    }

    #[tokio::test]
    async fn settings_round_trip_and_grants_are_recorded() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let project = projects::ActiveModel {
            name: Set("Shop".to_string()),
            repo_name: Set("shop".to_string()),
            repo_owner: Set("temps-tests".to_string()),
            directory: Set("/".to_string()),
            main_branch: Set("main".to_string()),
            slug: Set("shop".to_string()),
            preset: Set(Preset::NextJs),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project fixture");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("Production".to_string()),
            slug: Set("production".to_string()),
            host: Set("shop.example.test".to_string()),
            upstreams: Set(UpstreamList::default()),
            subdomain: Set("shop.example.test".to_string()),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment fixture");
        let user = users::ActiveModel {
            name: Set("Operator".to_string()),
            email: Set("operator@example.test".to_string()),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("user fixture");

        let service = IngressService::new(db.clone());
        // The environment trigger created its endpoint; nothing is stored.
        let settings = service
            .get_settings(project.id, environment.id)
            .await
            .unwrap();
        assert_eq!(settings.mode, IngressMode::Legacy);
        assert_eq!(settings.login_permission, None);
        assert!(!settings.login_enforced());

        let settings = service
            .update_settings(
                project.id,
                environment.id,
                IngressSettingsUpdate {
                    mode: Some(IngressMode::Enforce),
                    require_login: Some(true),
                },
                Some(user.id),
            )
            .await
            .unwrap();
        assert_eq!(settings.mode, IngressMode::Enforce);
        assert_eq!(
            settings.login_permission.as_deref(),
            Some(ENVIRONMENT_LOGIN_PERMISSION)
        );
        assert!(settings.login_enforced());

        // Asking again does not add a second login.
        service
            .update_settings(
                project.id,
                environment.id,
                IngressSettingsUpdate {
                    mode: None,
                    require_login: Some(true),
                },
                Some(user.id),
            )
            .await
            .unwrap();
        let stored = ingress_access_policies::Entity::find()
            .filter(ingress_access_policies::Column::EndpointId.eq(settings.endpoint_id))
            .all(db.as_ref())
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);

        let by_id = service
            .get_settings_by_environment(environment.id)
            .await
            .unwrap();
        assert_eq!(by_id, settings);

        let expires_at = Utc::now() + chrono::Duration::hours(12);
        let session = GrantSession {
            user_id: user.id,
            session_id: session_for(db.as_ref(), user.id).await,
        };
        let grant = service
            .record_login_grant(
                session,
                environment.id,
                "Shop.Example.Test",
                ENVIRONMENT_LOGIN_PERMISSION,
                expires_at,
            )
            .await
            .unwrap();
        let row = ingress_login_grants::Entity::find_by_id(grant.grant_id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("grant row");
        assert_eq!(row.host, "shop.example.test");
        assert_eq!(row.owner_id, i64::from(environment.id));
        assert_eq!(row.revoked_at, None);

        let settings = service
            .update_settings(
                project.id,
                environment.id,
                IngressSettingsUpdate {
                    mode: Some(IngressMode::Shadow),
                    require_login: Some(false),
                },
                Some(user.id),
            )
            .await
            .unwrap();
        assert_eq!(settings.mode, IngressMode::Shadow);
        assert_eq!(settings.login_permission, None);

        // Another project's id does not reach this environment.
        assert!(matches!(
            service
                .get_settings(project.id + 1000, environment.id)
                .await,
            Err(IngressError::EnvironmentNotFound { .. })
        ));
    }

    async fn session_for(db: &DatabaseConnection, user_id: i32) -> i32 {
        sessions::ActiveModel {
            user_id: Set(user_id),
            session_token: Set(format!("session-of-{user_id}")),
            expires_at: Set(Utc::now() + chrono::Duration::days(7)),
            mfa_pending: Set(false),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("session fixture")
        .id
    }

    struct NoNotifications;

    #[temps_core::async_trait::async_trait]
    impl temps_core::notifications::NotificationService for NoNotifications {
        async fn send_email(
            &self,
            _message: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }

        async fn send_notification(
            &self,
            _notification: temps_core::notifications::NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }

        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    async fn signed_in(db: &DatabaseConnection, name: &str) -> GrantSession {
        let user = users::ActiveModel {
            name: Set(name.to_string()),
            email: Set(format!("{name}@example.test")),
            email_verified: Set(true),
            must_change_password: Set(false),
            mfa_enabled: Set(false),
            created_at: Set(Utc::now()),
            updated_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("user fixture");
        GrantSession {
            user_id: user.id,
            session_id: session_for(db, user.id).await,
        }
    }

    fn issue(
        db: &Arc<DatabaseConnection>,
        session: GrantSession,
    ) -> tokio::task::JoinHandle<Result<IssuedLoginGrant, IngressError>> {
        let service = IngressService::new(db.clone());
        tokio::spawn(async move {
            service
                .record_login_grant(
                    session,
                    1,
                    "app.example.test",
                    ENVIRONMENT_LOGIN_PERMISSION,
                    Utc::now() + chrono::Duration::hours(12),
                )
                .await
        })
    }

    async fn live_grants(db: &DatabaseConnection, user_id: i32) -> usize {
        ingress_login_grants::Entity::find()
            .filter(ingress_login_grants::Column::UserId.eq(user_id))
            .filter(ingress_login_grants::Column::RevokedAt.is_null())
            .filter(ingress_login_grants::Column::ExpiresAt.gt(Utc::now()))
            .all(db)
            .await
            .expect("read grants")
            .len()
    }

    async fn backend_pid<C: ConnectionTrait>(conn: &C) -> i32 {
        conn.query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            "SELECT pg_backend_pid() AS pid",
        ))
        .await
        .expect("read backend pid")
        .expect("one row")
        .try_get("", "pid")
        .expect("pid")
    }

    /// The backend waiting for a lock `holder` has, and its statement.
    /// `None` when `task` finishes, or ten seconds pass, without one.
    async fn blocked_by<T>(
        db: &DatabaseConnection,
        holder: i32,
        task: &tokio::task::JoinHandle<T>,
    ) -> Option<(i32, String)> {
        for _ in 0..500 {
            let row = db
                .query_one(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    "SELECT pid, query FROM pg_stat_activity \
                     WHERE $1 = ANY(pg_blocking_pids(pid)) LIMIT 1",
                    vec![holder.into()],
                ))
                .await
                .expect("read blocked backends");
            if let Some(row) = row {
                return Some((
                    row.try_get("", "pid").expect("pid"),
                    row.try_get("", "query").expect("query"),
                ));
            }
            if task.is_finished() {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        None
    }

    /// The session is being ended when the grant is asked for: the request
    /// was authenticated, then sign-out deleted the session and revoked the
    /// grants it could see, and commits only after the grant's transaction
    /// has started.
    #[tokio::test]
    async fn a_session_ending_before_the_grant_commits_leaves_no_grant() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let session = signed_in(db.as_ref(), "signing-out").await;

        // What `AuthService::logout` runs, held before its commit.
        let sign_out = db.begin().await.expect("begin sign-out");
        sessions::Entity::delete_many()
            .filter(sessions::Column::UserId.eq(session.user_id))
            .exec(&sign_out)
            .await
            .expect("delete sessions");
        temps_auth::ingress_grants::revoke_for_user(&sign_out, session.user_id)
            .await
            .expect("revoke grants");

        let grant = issue(&db, session);
        let waited = blocked_by(db.as_ref(), backend_pid(&sign_out).await, &grant).await;
        sign_out.commit().await.expect("commit sign-out");
        let result = grant.await.expect("grant task");

        assert_eq!(
            live_grants(db.as_ref(), session.user_id).await,
            0,
            "a grant outlived the session it was issued from: {result:?}"
        );
        assert!(
            matches!(
                result,
                Err(IngressError::SessionEnded { user_id, session_id })
                    if user_id == session.user_id && session_id == session.session_id
            ),
            "{result:?}"
        );
        assert!(waited.is_some(), "the grant must wait for the sign-out");
    }

    /// The grant is being inserted when the user signs out: sign-out waits
    /// for it at the session row, so its revocation sees the grant.
    #[tokio::test]
    async fn a_session_ending_while_a_grant_is_issued_revokes_that_grant() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let session = signed_in(db.as_ref(), "issuing").await;

        // Holds the grant's transaction at its insert.
        let hold = db.begin().await.expect("begin hold");
        hold.execute_unprepared("LOCK TABLE ingress_login_grants IN SHARE MODE")
            .await
            .expect("lock grants table");
        let grant = issue(&db, session);
        let (issuing_pid, _) = blocked_by(db.as_ref(), backend_pid(&hold).await, &grant)
            .await
            .expect("the insert waits for the table lock");

        let auth = temps_auth::AuthService::new(
            db.clone(),
            Arc::new(NoNotifications),
            Arc::new(temps_core::EncryptionService::new_from_password(
                "ingress-test",
            )),
        );
        let sign_out = tokio::spawn(async move {
            auth.logout(session.user_id, &axum::http::HeaderMap::new())
                .await
        });
        let waiting = blocked_by(db.as_ref(), issuing_pid, &sign_out).await;
        hold.commit().await.expect("release grants table");

        let issued = grant.await.expect("grant task").expect("session was alive");
        sign_out.await.expect("sign-out task").expect("sign out");
        assert_eq!(
            live_grants(db.as_ref(), session.user_id).await,
            0,
            "grant {} outlived the session it was issued from",
            issued.grant_id
        );
        let (_, statement) = waiting.expect("sign-out must wait for the grant");
        assert!(
            statement.starts_with("DELETE FROM \"sessions\""),
            "sign-out must wait before it revokes grants, not at: {statement}"
        );
    }

    /// Deleting a user keeps their session rows and refuses them by
    /// `deleted_at`, so the grant checks the user under a lock too.
    #[tokio::test]
    async fn a_user_deleted_before_the_grant_commits_gets_no_grant() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let session = signed_in(db.as_ref(), "leaving").await;

        // What `UserService::delete_user` runs, held before its commit.
        let deletion = db.begin().await.expect("begin deletion");
        let user = users::Entity::find_by_id(session.user_id)
            .lock_exclusive()
            .one(&deletion)
            .await
            .expect("lock user")
            .expect("user exists");
        let mut user: users::ActiveModel = user.into();
        user.deleted_at = Set(Some(Utc::now()));
        user.update(&deletion).await.expect("soft-delete user");
        temps_auth::ingress_grants::revoke_for_user(&deletion, session.user_id)
            .await
            .expect("revoke grants");

        let grant = issue(&db, session);
        blocked_by(db.as_ref(), backend_pid(&deletion).await, &grant)
            .await
            .expect("the grant waits for the deletion");
        deletion.commit().await.expect("commit deletion");

        let result = grant.await.expect("grant task");
        assert!(
            matches!(result, Err(IngressError::SessionEnded { .. })),
            "{result:?}"
        );
        assert_eq!(live_grants(db.as_ref(), session.user_id).await, 0);
    }

    /// A database failure while checking the session is reported as one, not
    /// as a session that ended.
    #[tokio::test]
    async fn a_failed_session_check_is_not_a_session_that_ended() {
        let user = users::Model {
            id: 1,
            name: "Operator".to_string(),
            email: "operator@example.test".to_string(),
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
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![user]])
            .append_query_errors([DbErr::Custom("connection reset".into())])
            .into_connection();
        let result = issue(
            &Arc::new(db),
            GrantSession {
                user_id: 1,
                session_id: 2,
            },
        )
        .await
        .expect("grant task");
        assert!(
            matches!(
                result,
                Err(IngressError::Database {
                    environment_id: 1,
                    operation: "login grant insert",
                    ..
                })
            ),
            "{result:?}"
        );
    }

    /// Expired sessions, sign-ins still waiting for a second factor and
    /// another user's session issue nothing.
    #[tokio::test]
    async fn only_a_live_session_of_the_user_issues_a_grant() {
        let Some(test_db) = test_database().await else {
            return;
        };
        let db = test_db.connection_arc();
        let owner = signed_in(db.as_ref(), "owner").await;
        let neighbour = signed_in(db.as_ref(), "neighbour").await;
        let refused = |session: GrantSession| {
            let db = db.clone();
            async move {
                let result = issue(&db, session).await.expect("grant task");
                assert!(
                    matches!(result, Err(IngressError::SessionEnded { .. })),
                    "{session:?}: {result:?}"
                );
            }
        };

        refused(GrantSession {
            user_id: owner.user_id,
            session_id: neighbour.session_id,
        })
        .await;
        for change in [
            sessions::ActiveModel {
                id: Set(owner.session_id),
                mfa_pending: Set(true),
                ..Default::default()
            },
            sessions::ActiveModel {
                id: Set(owner.session_id),
                mfa_pending: Set(false),
                expires_at: Set(Utc::now() - chrono::Duration::seconds(1)),
                ..Default::default()
            },
        ] {
            change.update(db.as_ref()).await.expect("change session");
            refused(owner).await;
        }

        // The neighbour's own session is unaffected.
        issue(&db, neighbour)
            .await
            .expect("grant task")
            .expect("a live session issues a grant");
        assert_eq!(live_grants(db.as_ref(), owner.user_id).await, 0);
        assert_eq!(live_grants(db.as_ref(), neighbour.user_id).await, 1);
    }
}
