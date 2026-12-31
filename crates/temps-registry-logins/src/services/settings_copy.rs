// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! FOLLOW-UP: REMOVE IN THE RELEASE AFTER THE ONE THAT ADDS REGISTRY LOGINS.
//!
//! Until then the single registry login of the settings document
//! (`docker_registry`, password in plain text) is kept next to its encrypted
//! row, for two readers that know nothing of the row:
//!
//! - the previous release, after going back to it: without the copy, every
//!   private image pull would fail there;
//! - an API client that still writes `docker_registry` through
//!   `PUT /settings`.
//!
//! The settings document is therefore the authority for that one login: the
//! row follows it ([`RegistryLoginService::follow_settings`]), and a change
//! made to the row is written to it in the same transaction. Every other login exists only
//! encrypted.
//!
//! To remove it: follow the settings one last time at startup, then erase
//! `docker_registry` from the document, drop this module, its callers and the
//! `from_settings` column.

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DatabaseTransaction, EntityTrait,
    IntoActiveModel, QueryFilter, QuerySelect, Set, TransactionTrait,
};
use temps_config::DockerRegistrySettings;
use temps_core::secret_string::SecretString;
use temps_entities::{registry_login_projects, registry_logins};
use tracing::{info, warn};

use super::login_service::{taken, RegistryCredentials, RegistryLoginService};
use crate::address::RegistryAddress;
use crate::check::CheckStatus;
use crate::error::RegistryLoginError;

/// The login a settings document describes. `None`: it has no account.
pub(super) struct SettingsLogin {
    address: RegistryAddress,
    username: String,
    password: String,
    enabled: bool,
}

impl SettingsLogin {
    fn read(settings: &DockerRegistrySettings) -> Result<Option<Self>, RegistryLoginError> {
        let given = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
        let (Some(username), Some(password)) =
            (given(&settings.username), given(&settings.password))
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            address: RegistryAddress::from_settings(settings.registry_url.as_deref())?,
            username,
            password,
            enabled: settings.enabled,
        }))
    }

    pub(super) fn registry(&self) -> &str {
        &self.address.host
    }

    /// `None` when it is turned off.
    pub(super) fn into_credentials(self) -> Option<RegistryCredentials> {
        self.enabled.then(|| RegistryCredentials {
            login_id: 0,
            server_address: RegistryAddress::server_address(&self.address.host),
            username: self.username,
            password: SecretString::new(self.password),
        })
    }
}

impl RegistryLoginService {
    /// Bring the row in line with the settings document. Logged and
    /// swallowed on failure: the logins already stored keep working.
    pub async fn follow_settings(&self) {
        self.follow_settings_or_wait().await;
    }

    /// [`Self::follow_settings`]. Returns the login of the settings when it has
    /// no row yet because the encryption key is not known to be the right one:
    /// images are pulled with it as it is.
    pub(super) async fn follow_settings_or_wait(&self) -> Option<SettingsLogin> {
        let error = self.try_follow_settings().await.err()?;
        warn!("The registry login of the settings was not taken over: {error}");
        if !matches!(error, RegistryLoginError::KeyNotRecorded) {
            return None;
        }
        self.settings_login(self.db.as_ref())
            .await
            .inspect_err(|error| warn!("It could not be read either: {error}"))
            .ok()
            .flatten()
    }

    pub(crate) async fn try_follow_settings(&self) -> Result<(), RegistryLoginError> {
        let wanted = self.settings_login(self.db.as_ref()).await?;
        let stored = registry_logins::Entity::find()
            .filter(registry_logins::Column::FromSettings.eq(true))
            .one(self.db.as_ref())
            .await
            .map_err(RegistryLoginError::database("read"))?;
        match (&wanted, &stored) {
            (None, None) => Ok(()),
            (Some(wanted), Some(row)) if self.matches(wanted, row) => Ok(()),
            _ => self.settle().await,
        }
    }

    /// Read straight from the database, and only this section: a cached
    /// document may be older than the row, and one that does not decode reads
    /// as defaults, which would look like a removed login.
    async fn settings_login<C: ConnectionTrait>(
        &self,
        db: &C,
    ) -> Result<Option<SettingsLogin>, RegistryLoginError> {
        let settings = self
            .config
            .get_docker_registry_settings_in(db)
            .await
            .map_err(|source| RegistryLoginError::Settings {
                operation: "read",
                source,
            })?;
        SettingsLogin::read(&settings)
    }

    fn matches(&self, wanted: &SettingsLogin, row: &registry_logins::Model) -> bool {
        row.registry == wanted.address.host
            && row.plain_http == wanted.address.plain_http
            && row.username == wanted.username
            && row.enabled == wanted.enabled
            // A row that cannot be decrypted is written again.
            && self
                .password_of(row)
                .is_ok_and(|password| password == wanted.password)
    }

    /// Compare again with the row locked. A change made through the API
    /// commits the settings and the row together, so what is read under the
    /// lock is never older than the row.
    async fn settle(&self) -> Result<(), RegistryLoginError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(RegistryLoginError::database("save"))?;
        let stored = registry_logins::Entity::find()
            .filter(registry_logins::Column::FromSettings.eq(true))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(RegistryLoginError::database("read"))?;
        match (self.settings_login(&txn).await?, stored) {
            (None, None) => return Ok(()),
            (Some(wanted), Some(row)) if self.matches(&wanted, &row) => return Ok(()),
            (None, Some(row)) => {
                registry_logins::Entity::delete_by_id(row.id)
                    .exec(&txn)
                    .await
                    .map_err(RegistryLoginError::database("delete"))?;
                info!(
                    login_id = row.id,
                    "Removing a registry login that was removed from the settings"
                );
            }
            // Nobody entered the password just now: it is in the settings, where
            // it can still be read.
            (Some(_), _)
                if !temps_config::installation_key_is_recorded(&txn, &self.encryption)
                    .await
                    .map_err(RegistryLoginError::database("save"))? =>
            {
                return Err(RegistryLoginError::KeyNotRecorded);
            }
            (Some(wanted), None) => {
                let registry = wanted.address.host.clone();
                match self.take_over(&txn, wanted).await {
                    // Another process did the same a moment ago, or a login
                    // that someone made on purpose already serves it.
                    Err(RegistryLoginError::RegistryTaken { .. }) => return Ok(()),
                    other => other?,
                }
                info!(
                    registry,
                    "Encrypted the registry login kept in the settings"
                );
            }
            (Some(wanted), Some(row)) => {
                let registry = wanted.address.host.clone();
                let save = RegistryLoginError::database("save");
                // Nested: a refused write must not end the outer transaction.
                let attempt = txn.begin().await.map_err(save)?;
                match self.catch_up(&attempt, wanted, row.clone()).await {
                    Ok(()) => attempt
                        .commit()
                        .await
                        .map_err(RegistryLoginError::database("save"))?,
                    Err(RegistryLoginError::RegistryTaken { .. }) => {
                        attempt
                            .rollback()
                            .await
                            .map_err(RegistryLoginError::database("save"))?;
                        if !row.enabled {
                            return Ok(());
                        }
                        Self::turn_off(&txn, row, &registry).await?;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        txn.commit()
            .await
            .map_err(RegistryLoginError::database("save"))
    }

    async fn take_over(
        &self,
        txn: &DatabaseTransaction,
        wanted: SettingsLogin,
    ) -> Result<(), RegistryLoginError> {
        registry_logins::ActiveModel {
            name: Set(wanted.address.host.clone()),
            registry: Set(wanted.address.host.clone()),
            plain_http: Set(wanted.address.plain_http),
            username: Set(wanted.username),
            password_encrypted: Set(self.encrypt(0, &wanted.password)?),
            enabled: Set(wanted.enabled),
            all_projects: Set(true),
            from_settings: Set(true),
            check_status: Set(CheckStatus::Unchecked.as_str().to_string()),
            revision: Set(1),
            ..Default::default()
        }
        .insert(txn)
        .await
        .map_err(|error| taken(error, &wanted.address.host, "save"))?;
        Ok(())
    }

    async fn catch_up(
        &self,
        txn: &DatabaseTransaction,
        wanted: SettingsLogin,
        row: registry_logins::Model,
    ) -> Result<(), RegistryLoginError> {
        let login_id = row.id;
        let registry = wanted.address.host;
        let moved = row.registry != registry;
        let revision = row.revision + 1;
        let mut row = row.into_active_model();
        row.registry = Set(registry.clone());
        row.plain_http = Set(wanted.address.plain_http);
        row.username = Set(wanted.username);
        row.password_encrypted = Set(self.encrypt(login_id, &wanted.password)?);
        row.enabled = Set(wanted.enabled);
        row.check_status = Set(CheckStatus::Unchecked.as_str().to_string());
        row.check_detail = Set(None);
        row.checked_at = Set(None);
        row.revision = Set(revision);
        row.update(txn)
            .await
            .map_err(|error| taken(error, &registry, "save"))?;
        if moved {
            registry_login_projects::Entity::update_many()
                .col_expr(
                    registry_login_projects::Column::Registry,
                    sea_orm::sea_query::Expr::value(registry.clone()),
                )
                .filter(registry_login_projects::Column::RegistryLoginId.eq(login_id))
                .exec(txn)
                .await
                .map_err(|error| taken(error, &registry, "save the projects of"))?;
        }
        info!(
            login_id,
            registry, "Updating a registry login from the settings"
        );
        Ok(())
    }

    /// The settings moved on to a registry that a login made on purpose
    /// already serves. The row cannot follow, and must not go on pulling with
    /// a login the settings no longer hold. It is kept, turned off, because
    /// the projects it is limited to are known only here.
    async fn turn_off(
        txn: &DatabaseTransaction,
        row: registry_logins::Model,
        registry: &str,
    ) -> Result<(), RegistryLoginError> {
        let (login_id, revision) = (row.id, row.revision + 1);
        let detail = format!(
            "Turned off: the platform settings now hold a login for {registry}, \
             which another login already serves."
        );
        let mut row = row.into_active_model();
        row.enabled = Set(false);
        row.check_status = Set(CheckStatus::Unchecked.as_str().to_string());
        row.check_detail = Set(Some(detail));
        row.checked_at = Set(None);
        row.revision = Set(revision);
        row.update(txn)
            .await
            .map_err(RegistryLoginError::database("save"))?;
        warn!(
            login_id,
            registry,
            "Turned off the registry login of the settings: they now name a registry that \
             another login already serves"
        );
        Ok(())
    }

    /// Keep the plain copy in step with a changed row, in the transaction
    /// that changes it: a new password must not be stored without the project
    /// limits that came with it. `password` is `None` when it did not change;
    /// the copy must then still be the login the row was `before`, or the
    /// result would pair one login's password with another's registry.
    pub(super) async fn write_settings_copy(
        &self,
        txn: &DatabaseTransaction,
        before: &registry_logins::Model,
        row: &registry_logins::Model,
        password: Option<&str>,
    ) -> Result<(), RegistryLoginError> {
        let mut differs = false;
        let address = RegistryAddress {
            host: row.registry.clone(),
            plain_http: row.plain_http,
        };
        let (url, username, enabled) =
            (address.to_settings_url(), row.username.clone(), row.enabled);
        let password = password.map(str::to_string);
        self.config
            .update_docker_registry_settings_in(txn, |settings| {
                // Read under the settings lock, so nothing is saved between.
                differs = password.is_none()
                    && !matches!(
                        SettingsLogin::read(settings),
                        Ok(Some(copy)) if self.matches(&copy, before)
                    );
                if differs {
                    return;
                }
                settings.registry_url = Some(url);
                settings.username = Some(username);
                settings.enabled = enabled;
                if password.is_some() {
                    settings.password = password;
                }
            })
            .await
            .map_err(|source| RegistryLoginError::Settings {
                operation: "save",
                source,
            })?;
        if differs {
            return Err(RegistryLoginError::SettingsDiffer { login_id: row.id });
        }
        Ok(())
    }

    pub(super) async fn clear_settings_copy(
        &self,
        txn: &DatabaseTransaction,
    ) -> Result<(), RegistryLoginError> {
        self.config
            .update_docker_registry_settings_in(txn, |settings| {
                *settings = DockerRegistrySettings::default();
            })
            .await
            .map_err(|source| RegistryLoginError::Settings {
                operation: "remove",
                source,
            })?;
        Ok(())
    }
}
