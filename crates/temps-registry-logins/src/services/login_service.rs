// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Storing registry logins, and choosing the one that pulls an image.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbErr,
    EntityTrait, IntoActiveModel, JoinType, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect,
    RelationTrait, Set, SqlErr, TransactionTrait,
};
use temps_config::ConfigService;
use temps_core::pagination::PageQuery;
use temps_core::secret_string::SecretString;
use temps_core::EncryptionService;
use temps_entities::{projects, registry_login_projects, registry_logins};
use tracing::warn;

use super::settings_copy::SettingsLogin;
use crate::address::{registry_of_image, RegistryAddress};
use crate::check::{CheckResult, CheckStatus};
use crate::error::RegistryLoginError;

/// More than anyone lists by hand, and a bound on one request's work.
const MAX_PROJECTS: usize = 500;
const MAX_TEXT: usize = 255;
/// Cloud registries hand out tokens of a few kilobytes as passwords.
const MAX_PASSWORD: usize = 16 * 1024;

/// A stored login. `Debug` and every response leave the password out.
#[derive(Clone, PartialEq)]
pub struct RegistryLogin {
    pub(crate) row: registry_logins::Model,
    /// `None`: every project.
    pub project_ids: Option<Vec<i32>>,
}

impl RegistryLogin {
    pub fn id(&self) -> i32 {
        self.row.id
    }

    pub fn row(&self) -> &registry_logins::Model {
        &self.row
    }
}

impl std::fmt::Debug for RegistryLogin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryLogin")
            .field("id", &self.row.id)
            .field("registry", &self.row.registry)
            .field("project_ids", &self.project_ids)
            .finish_non_exhaustive()
    }
}

/// What the container engine needs to pull with a login.
#[derive(Clone, PartialEq, Eq)]
pub struct RegistryCredentials {
    pub login_id: i32,
    /// As Docker names the registry in a login.
    pub server_address: String,
    pub username: String,
    pub password: SecretString,
}

impl std::fmt::Debug for RegistryCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryCredentials")
            .field("login_id", &self.login_id)
            .field("server_address", &self.server_address)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct NewRegistryLogin {
    /// Defaults to the registry's host.
    pub name: Option<String>,
    pub registry: String,
    pub username: String,
    pub password: SecretString,
    /// `None`: every project.
    pub project_ids: Option<Vec<i32>>,
    pub expires_at: Option<DateTime<Utc>>,
    pub enabled: bool,
}

/// `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct RegistryLoginChange {
    pub name: Option<String>,
    pub registry: Option<String>,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    pub project_ids: Option<Option<Vec<i32>>>,
    pub expires_at: Option<Option<DateTime<Utc>>>,
    pub enabled: Option<bool>,
    pub expected_revision: Option<i32>,
}

pub struct RegistryLoginService {
    pub(super) db: Arc<DatabaseConnection>,
    pub(super) encryption: Arc<EncryptionService>,
    pub(super) config: Arc<ConfigService>,
}

impl RegistryLoginService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        encryption: Arc<EncryptionService>,
        config: Arc<ConfigService>,
    ) -> Self {
        Self {
            db,
            encryption,
            config,
        }
    }

    pub async fn list(
        &self,
        page: PageQuery,
    ) -> Result<(Vec<RegistryLogin>, u64), RegistryLoginError> {
        self.follow_settings().await;
        let (_, page_size) = page.normalize();
        let pages = registry_logins::Entity::find()
            .order_by_desc(registry_logins::Column::CreatedAt)
            .order_by_desc(registry_logins::Column::Id)
            .paginate(self.db.as_ref(), page_size);
        let total = pages
            .num_items()
            .await
            .map_err(RegistryLoginError::database("count"))?;
        let rows = pages
            .fetch_page(page.page_index())
            .await
            .map_err(RegistryLoginError::database("list"))?;
        Ok((self.with_projects(self.db.as_ref(), rows).await?, total))
    }

    /// Enabled logins with an ID above `after`, for the periodic check.
    pub(crate) async fn enabled_after(
        &self,
        after: i32,
        limit: u64,
    ) -> Result<Vec<RegistryLogin>, RegistryLoginError> {
        let rows = registry_logins::Entity::find()
            .filter(registry_logins::Column::Enabled.eq(true))
            .filter(registry_logins::Column::Id.gt(after))
            .order_by_asc(registry_logins::Column::Id)
            .limit(limit)
            .all(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        Ok(rows
            .into_iter()
            .map(|row| RegistryLogin {
                row,
                project_ids: None,
            })
            .collect())
    }

    pub async fn get(&self, login_id: i32) -> Result<RegistryLogin, RegistryLoginError> {
        self.read(self.db.as_ref(), login_id).await
    }

    pub async fn create(&self, new: NewRegistryLogin) -> Result<RegistryLogin, RegistryLoginError> {
        self.follow_settings().await;
        let address = RegistryAddress::parse(&new.registry)?;
        let name = match new.name {
            Some(name) => text("name", name)?,
            None => address.host.clone(),
        };
        let username = text("username", new.username)?;
        let project_ids = new.project_ids.map(project_set).transpose()?;
        let password_encrypted = self.encrypt(0, password(&new.password)?)?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(RegistryLoginError::database("save"))?;
        let row = registry_logins::ActiveModel {
            name: Set(name),
            registry: Set(address.host.clone()),
            plain_http: Set(address.plain_http),
            username: Set(username),
            password_encrypted: Set(password_encrypted),
            enabled: Set(new.enabled),
            all_projects: Set(project_ids.is_none()),
            from_settings: Set(false),
            expires_at: Set(new.expires_at),
            check_status: Set(CheckStatus::Unchecked.as_str().to_string()),
            revision: Set(1),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(|error| taken(error, &address.host, "save"))?;
        if let Some(projects) = &project_ids {
            set_projects(&txn, row.id, &address.host, projects).await?;
        }
        txn.commit()
            .await
            .map_err(RegistryLoginError::database("save"))?;
        Ok(RegistryLogin {
            row,
            project_ids: project_ids.map(|ids| ids.into_iter().collect()),
        })
    }

    /// Returns the login before and after the change.
    pub async fn update(
        &self,
        login_id: i32,
        change: RegistryLoginChange,
    ) -> Result<(RegistryLogin, RegistryLogin), RegistryLoginError> {
        self.follow_settings().await;
        let address = change
            .registry
            .as_deref()
            .map(RegistryAddress::parse)
            .transpose()?;
        let name = change.name.map(|name| text("name", name)).transpose()?;
        let username = change
            .username
            .map(|username| text("username", username))
            .transpose()?;
        let new_password = change
            .password
            .as_ref()
            .map(|given| password(given).map(str::to_string))
            .transpose()?;
        let project_ids = change
            .project_ids
            .map(|ids| ids.map(project_set).transpose())
            .transpose()?;

        let txn = self
            .db
            .begin()
            .await
            .map_err(RegistryLoginError::database("save"))?;
        let before = self.lock(&txn, login_id, change.expected_revision).await?;
        let address = address.unwrap_or_else(|| RegistryAddress {
            host: before.row.registry.clone(),
            plain_http: before.row.plain_http,
        });
        let moved =
            address.host != before.row.registry || address.plain_http != before.row.plain_http;
        if moved && new_password.is_none() {
            return Err(RegistryLoginError::PasswordNeeded {
                login_id,
                registry: address.host,
            });
        }
        let account_changed = moved
            || new_password.is_some()
            || username
                .as_ref()
                .is_some_and(|name| *name != before.row.username);

        let mut row = before.row.clone().into_active_model();
        if let Some(name) = name {
            row.name = Set(name);
        }
        if let Some(username) = username {
            row.username = Set(username);
        }
        if let Some(new_password) = &new_password {
            row.password_encrypted = Set(self.encrypt(login_id, new_password)?);
        }
        if let Some(expires_at) = change.expires_at {
            row.expires_at = Set(expires_at);
        }
        if let Some(enabled) = change.enabled {
            row.enabled = Set(enabled);
        }
        let project_ids = project_ids.unwrap_or_else(|| {
            before
                .project_ids
                .as_ref()
                .map(|ids| ids.iter().copied().collect())
        });
        row.registry = Set(address.host.clone());
        row.plain_http = Set(address.plain_http);
        row.all_projects = Set(project_ids.is_none());
        row.revision = Set(before.row.revision + 1);
        if account_changed {
            row.check_status = Set(CheckStatus::Unchecked.as_str().to_string());
            row.check_detail = Set(None);
            row.checked_at = Set(None);
        }
        let row = row
            .update(&txn)
            .await
            .map_err(|error| taken(error, &address.host, "save"))?;
        clear_projects(&txn, login_id).await?;
        if let Some(projects) = &project_ids {
            set_projects(&txn, login_id, &address.host, projects).await?;
        }
        if row.from_settings {
            self.write_settings_copy(&txn, &before.row, &row, new_password.as_deref())
                .await?;
        }
        txn.commit()
            .await
            .map_err(RegistryLoginError::database("save"))?;
        if row.from_settings {
            self.config.invalidate_settings_cache().await;
        }
        let after = RegistryLogin {
            row,
            project_ids: project_ids.map(|ids| ids.into_iter().collect()),
        };
        Ok((before, after))
    }

    /// Returns the login that was deleted.
    pub async fn delete(&self, login_id: i32) -> Result<RegistryLogin, RegistryLoginError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(RegistryLoginError::database("delete"))?;
        let login = self.lock(&txn, login_id, None).await?;
        registry_logins::Entity::delete_by_id(login_id)
            .exec(&txn)
            .await
            .map_err(RegistryLoginError::database("delete"))?;
        if login.row.from_settings {
            self.clear_settings_copy(&txn).await?;
        }
        txn.commit()
            .await
            .map_err(RegistryLoginError::database("delete"))?;
        if login.row.from_settings {
            self.config.invalidate_settings_cache().await;
        }
        Ok(login)
    }

    /// The login that pulls `image` for a project: the project's own login
    /// for that registry, else the one that serves every project.
    ///
    /// Only the registry the image names is considered, so a password is
    /// never sent anywhere else.
    pub async fn credentials_for(
        &self,
        project_id: i32,
        image: &str,
    ) -> Result<Option<RegistryCredentials>, RegistryLoginError> {
        let Some(registry) = registry_of_image(image) else {
            return Ok(None);
        };
        let waiting = self.settings_login_for(project_id).await?;
        let enabled = || {
            registry_logins::Entity::find()
                .filter(registry_logins::Column::Registry.eq(registry.as_str()))
                .filter(registry_logins::Column::Enabled.eq(true))
        };
        let own = enabled()
            .filter(registry_logins::Column::AllProjects.eq(false))
            .join(
                JoinType::InnerJoin,
                registry_logins::Relation::Projects.def(),
            )
            .filter(registry_login_projects::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        let row = match own {
            Some(row) => Some(row),
            None => enabled()
                .filter(registry_logins::Column::AllProjects.eq(true))
                .one(self.db.as_ref())
                .await
                .map_err(RegistryLoginError::database("read"))?,
        };
        // Nobody made a login for it on purpose, and the settings know better.
        if let (Some(login), true) = (waiting, row.as_ref().is_none_or(|row| row.from_settings)) {
            let registry_matches = login.registry() == registry;
            return Ok(login.into_credentials().filter(|_| registry_matches));
        }
        row.map(|row| self.credentials_of(row)).transpose()
    }

    /// The login of the settings while it waits for the right encryption key,
    /// when it serves the project. Its row, if it has one, says which it serves,
    /// also while its password cannot be read or brought up to date.
    async fn settings_login_for(
        &self,
        project_id: i32,
    ) -> Result<Option<SettingsLogin>, RegistryLoginError> {
        let Some(login) = self.follow_settings_or_wait().await else {
            return Ok(None);
        };
        let row = registry_logins::Entity::find()
            .filter(registry_logins::Column::FromSettings.eq(true))
            .one(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        let Some(row) = row.filter(|row| !row.all_projects) else {
            return Ok(Some(login));
        };
        let serves = registry_login_projects::Entity::find()
            .filter(registry_login_projects::Column::RegistryLoginId.eq(row.id))
            .filter(registry_login_projects::Column::ProjectId.eq(project_id))
            .one(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?
            .is_some();
        Ok(serves.then_some(login))
    }

    /// [`Self::credentials_for`] for a pull that can go ahead without: a
    /// public image needs no login, so a login that cannot be read is
    /// reported and the registry decides.
    pub async fn credentials_or_none(
        &self,
        project_id: i32,
        image: &str,
    ) -> Option<RegistryCredentials> {
        self.credentials_for(project_id, image)
            .await
            .unwrap_or_else(|error| {
                warn!(
                    project_id,
                    image,
                    "Pulling without a registry login, because it could not be read: {error}"
                );
                None
            })
    }

    /// One login per registry, for a build: which registries it pulls from is
    /// known only once its Dockerfile is read. The project's own login goes
    /// before the one for every project, as in [`Self::credentials_for`].
    ///
    /// A login that cannot be read is reported and left out, and so is the
    /// other login for its registry.
    pub async fn credentials_for_project(
        &self,
        project_id: i32,
    ) -> Result<Vec<RegistryCredentials>, RegistryLoginError> {
        let waiting = self.settings_login_for(project_id).await?;
        let enabled =
            || registry_logins::Entity::find().filter(registry_logins::Column::Enabled.eq(true));
        let own = enabled()
            .filter(registry_logins::Column::AllProjects.eq(false))
            .join(
                JoinType::InnerJoin,
                registry_logins::Relation::Projects.def(),
            )
            .filter(registry_login_projects::Column::ProjectId.eq(project_id))
            .all(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        let shared = enabled()
            .filter(registry_logins::Column::AllProjects.eq(true))
            .all(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        let mut registries = HashSet::new();
        let mut credentials: Vec<_> = own
            .into_iter()
            .chain(shared)
            .filter(|row| waiting.is_none() || !row.from_settings)
            .filter(|row| registries.insert(row.registry.clone()))
            .filter_map(|row| {
                self.credentials_of(row)
                    .inspect_err(|error| {
                        warn!(
                            project_id,
                            "Building without a registry login, because it could not be read: \
                             {error}"
                        );
                    })
                    .ok()
            })
            .collect();
        credentials.extend(
            waiting
                .filter(|login| !registries.contains(login.registry()))
                .and_then(SettingsLogin::into_credentials),
        );
        Ok(credentials)
    }

    fn credentials_of(
        &self,
        row: registry_logins::Model,
    ) -> Result<RegistryCredentials, RegistryLoginError> {
        Ok(RegistryCredentials {
            login_id: row.id,
            server_address: RegistryAddress::server_address(&row.registry),
            password: SecretString::new(self.password_of(&row)?),
            username: row.username,
        })
    }

    /// Store what a check found, unless the login changed meanwhile. Returns
    /// whether it was stored: what was found is about the login as it was.
    pub(crate) async fn record_check(
        &self,
        login: &RegistryLogin,
        result: &CheckResult,
    ) -> Result<bool, RegistryLoginError> {
        let updated = registry_logins::Entity::update_many()
            .col_expr(
                registry_logins::Column::CheckStatus,
                Expr::value(result.status.as_str()),
            )
            .col_expr(
                registry_logins::Column::CheckDetail,
                Expr::value(result.detail.clone()),
            )
            .col_expr(
                registry_logins::Column::CheckedAt,
                Expr::value(Some(Utc::now())),
            )
            .filter(registry_logins::Column::Id.eq(login.row.id))
            .filter(registry_logins::Column::Revision.eq(login.row.revision))
            .exec(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("record the check of"))?;
        Ok(updated.rows_affected > 0)
    }

    pub(crate) fn password_of(
        &self,
        row: &registry_logins::Model,
    ) -> Result<String, RegistryLoginError> {
        self.encryption
            .decrypt_string(&row.password_encrypted)
            .map_err(|source| RegistryLoginError::Encryption {
                operation: "decrypt",
                login_id: row.id,
                source,
            })
    }

    pub(super) fn encrypt(
        &self,
        login_id: i32,
        password: &str,
    ) -> Result<String, RegistryLoginError> {
        self.encryption
            .encrypt_string_in("registry_logins.password_encrypted", password)
            .map_err(|source| RegistryLoginError::Encryption {
                operation: "encrypt",
                login_id,
                source,
            })
    }

    async fn lock(
        &self,
        txn: &DatabaseTransaction,
        login_id: i32,
        expected_revision: Option<i32>,
    ) -> Result<RegistryLogin, RegistryLoginError> {
        registry_logins::Entity::find_by_id(login_id)
            .lock_exclusive()
            .one(txn)
            .await
            .map_err(RegistryLoginError::database("read"))?
            .ok_or(RegistryLoginError::NotFound { login_id })?;
        let login = self.read(txn, login_id).await?;
        match expected_revision {
            Some(expected_revision) if expected_revision != login.row.revision => {
                Err(RegistryLoginError::StaleWrite {
                    login_id,
                    expected_revision,
                })
            }
            _ => Ok(login),
        }
    }

    async fn read<C: ConnectionTrait>(
        &self,
        db: &C,
        login_id: i32,
    ) -> Result<RegistryLogin, RegistryLoginError> {
        let row = registry_logins::Entity::find_by_id(login_id)
            .one(db)
            .await
            .map_err(RegistryLoginError::database("read"))?
            .ok_or(RegistryLoginError::NotFound { login_id })?;
        self.with_projects(db, vec![row])
            .await?
            .pop()
            .ok_or(RegistryLoginError::NotFound { login_id })
    }

    async fn with_projects<C: ConnectionTrait>(
        &self,
        db: &C,
        rows: Vec<registry_logins::Model>,
    ) -> Result<Vec<RegistryLogin>, RegistryLoginError> {
        let limited: Vec<i32> = rows
            .iter()
            .filter(|row| !row.all_projects)
            .map(|row| row.id)
            .collect();
        let mut projects: HashMap<i32, Vec<i32>> = HashMap::new();
        if !limited.is_empty() {
            for entry in registry_login_projects::Entity::find()
                .filter(registry_login_projects::Column::RegistryLoginId.is_in(limited))
                .order_by_asc(registry_login_projects::Column::ProjectId)
                .all(db)
                .await
                .map_err(RegistryLoginError::database("read the projects of"))?
            {
                projects
                    .entry(entry.registry_login_id)
                    .or_default()
                    .push(entry.project_id);
            }
        }
        Ok(rows
            .into_iter()
            .map(|row| RegistryLogin {
                project_ids: (!row.all_projects)
                    .then(|| projects.remove(&row.id).unwrap_or_default()),
                row,
            })
            .collect())
    }
}

fn text(field: &'static str, value: String) -> Result<String, RegistryLoginError> {
    let value = value.trim();
    let reason = if value.is_empty() {
        "it is empty"
    } else if value.chars().count() > MAX_TEXT {
        "it is longer than 255 characters"
    } else if value.chars().any(char::is_control) {
        "it contains a control character"
    } else {
        return Ok(value.to_string());
    };
    Err(RegistryLoginError::InvalidField { field, reason })
}

fn password(value: &SecretString) -> Result<&str, RegistryLoginError> {
    let reason = if value.is_empty() {
        "it is empty"
    } else if value.expose().len() > MAX_PASSWORD {
        "it is longer than 16 KiB"
    } else {
        return Ok(value.expose());
    };
    Err(RegistryLoginError::InvalidField {
        field: "password",
        reason,
    })
}

fn project_set(ids: Vec<i32>) -> Result<BTreeSet<i32>, RegistryLoginError> {
    let ids: BTreeSet<i32> = ids.into_iter().collect();
    let reason = if ids.is_empty() {
        "name at least one project, or leave it out for every project"
    } else if ids.len() > MAX_PROJECTS {
        "a login can be limited to at most 500 projects"
    } else {
        return Ok(ids);
    };
    Err(RegistryLoginError::InvalidField {
        field: "project_ids",
        reason,
    })
}

async fn clear_projects(
    txn: &DatabaseTransaction,
    login_id: i32,
) -> Result<(), RegistryLoginError> {
    registry_login_projects::Entity::delete_many()
        .filter(registry_login_projects::Column::RegistryLoginId.eq(login_id))
        .exec(txn)
        .await
        .map_err(RegistryLoginError::database("save the projects of"))?;
    Ok(())
}

async fn set_projects(
    txn: &DatabaseTransaction,
    login_id: i32,
    registry: &str,
    project_ids: &BTreeSet<i32>,
) -> Result<(), RegistryLoginError> {
    // Every project it was limited to is gone: it stays limited to none.
    if project_ids.is_empty() {
        return Ok(());
    }
    let known: BTreeSet<i32> = projects::Entity::find()
        .select_only()
        .column(projects::Column::Id)
        .filter(projects::Column::Id.is_in(project_ids.iter().copied()))
        .into_tuple::<i32>()
        .all(txn)
        .await
        .map_err(RegistryLoginError::database("read the projects of"))?
        .into_iter()
        .collect();
    if let Some(&project_id) = project_ids.difference(&known).next() {
        return Err(RegistryLoginError::ProjectNotFound { project_id });
    }
    registry_login_projects::Entity::insert_many(project_ids.iter().map(|&project_id| {
        registry_login_projects::ActiveModel {
            registry_login_id: Set(login_id),
            project_id: Set(project_id),
            registry: Set(registry.to_string()),
        }
    }))
    .exec_without_returning(txn)
    .await
    .map_err(|error| match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => RegistryLoginError::ProjectTaken {
            registry: registry.to_string(),
        },
        _ => RegistryLoginError::Database {
            operation: "save the projects of",
            source: error,
        },
    })?;
    Ok(())
}

pub(super) fn taken(error: DbErr, registry: &str, operation: &'static str) -> RegistryLoginError {
    match error.sql_err() {
        Some(SqlErr::UniqueConstraintViolation(_)) => RegistryLoginError::RegistryTaken {
            registry: registry.to_string(),
        },
        _ => RegistryLoginError::Database {
            operation,
            source: error,
        },
    }
}
