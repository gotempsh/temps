// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use temps_config::ConfigServiceError;
use temps_core::EncryptionError;
use thiserror::Error;

use crate::address::RegistryAddressError;

#[derive(Debug, Error)]
pub enum RegistryLoginError {
    #[error("Registry login {login_id} not found")]
    NotFound { login_id: i32 },

    #[error("Project {project_id} not found, so a registry login cannot be limited to it")]
    ProjectNotFound { project_id: i32 },

    #[error(transparent)]
    InvalidAddress(#[from] RegistryAddressError),

    #[error("Invalid {field}: {reason}")]
    InvalidField {
        field: &'static str,
        reason: &'static str,
    },

    /// Otherwise whoever may edit a login could have its stored password sent
    /// to a registry of their own.
    #[error(
        "Registry login {login_id} moves to '{registry}', so its password must be given again; \
         the stored one is only ever sent to the registry it was saved for"
    )]
    PasswordNeeded { login_id: i32, registry: String },

    #[error(
        "Another login already serves every project for '{registry}'; change that one, or limit \
         this one to some projects"
    )]
    RegistryTaken { registry: String },

    #[error("One of these projects already has its own login for '{registry}'")]
    ProjectTaken { registry: String },

    #[error(
        "Registry login {login_id} changed since it was read (revision {expected_revision}); \
         reload it and apply the change again"
    )]
    StaleWrite {
        login_id: i32,
        expected_revision: i32,
    },

    /// The settings were saved between the read and this change. Writing one
    /// part of the login over them would pair it with a password it was never
    /// saved with.
    #[error(
        "Registry login {login_id} and its copy in the settings no longer agree; reload it, or \
         give its password with the change to replace both"
    )]
    SettingsDiffer { login_id: i32 },

    #[error("Could not {operation} the password of registry login {login_id}: {source}")]
    Encryption {
        operation: &'static str,
        login_id: i32,
        #[source]
        source: EncryptionError,
    },

    #[error(
        "The registry login of the settings was left as it is: this server's encryption key was \
         not seen to open what is already encrypted in the database"
    )]
    KeyNotRecorded,

    #[error("Could not {operation} the registry login in the settings: {source}")]
    Settings {
        operation: &'static str,
        #[source]
        source: ConfigServiceError,
    },

    #[error("Could not {operation} registry logins: {source}")]
    Database {
        operation: &'static str,
        #[source]
        source: sea_orm::DbErr,
    },
}

impl RegistryLoginError {
    pub(crate) fn database(operation: &'static str) -> impl FnOnce(sea_orm::DbErr) -> Self {
        move |source| Self::Database { operation, source }
    }
}
