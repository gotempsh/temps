// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What a caller is told when a variable or a secret cannot be served.

use temps_core::problemdetails::Problem;

impl From<crate::services::env_var_service::EnvVarError> for Problem {
    fn from(err: crate::services::env_var_service::EnvVarError) -> Self {
        use crate::services::env_var_service::EnvVarError;
        match err {
            EnvVarError::NotFound(msg) => {
                temps_core::error_builder::not_found().detail(msg).build()
            }
            EnvVarError::EnvironmentNotFound { .. } => temps_core::error_builder::not_found()
                .title("Environment not found")
                .detail(err.to_string())
                .build(),
            EnvVarError::InvalidInput(msg) => {
                temps_core::error_builder::bad_request().detail(msg).build()
            }
            EnvVarError::InvalidKey { ref source, .. } => temps_core::error_builder::bad_request()
                .title("Invalid environment variable name")
                .detail(source.to_string())
                .value("field", source.field())
                .build(),
            EnvVarError::DatabaseConnectionError(msg) => {
                temps_core::error_builder::internal_server_error()
                    .detail(msg)
                    .build()
            }
            EnvVarError::DatabaseError { reason } => {
                temps_core::error_builder::internal_server_error()
                    .detail(reason)
                    .build()
            }
            EnvVarError::EncryptionFailed { .. } => {
                temps_core::error_builder::internal_server_error()
                    .detail(err.to_string())
                    .build()
            }
            EnvVarError::KeyNotRecorded { .. } => temps_core::error_builder::conflict()
                .title("Encryption key not confirmed")
                .detail(err.to_string())
                .build(),
            EnvVarError::DecryptionFailed { .. } => temps_core::error_builder::conflict()
                .title("Stored value cannot be read")
                .detail(err.to_string())
                .build(),
            EnvVarError::CannotDemoteSecret { .. } => temps_core::error_builder::bad_request()
                .title("Secret cannot be converted back to a regular variable")
                .detail(err.to_string())
                .build(),
            EnvVarError::SecretValueRequired { .. } => temps_core::error_builder::bad_request()
                .detail(err.to_string())
                .build(),
            EnvVarError::SecretValueCannotBeRevealed { .. } => {
                temps_core::error_builder::forbidden()
                    .title("Secret environment variable is write-only")
                    .detail(err.to_string())
                    .build()
            }
            EnvVarError::SecretValueRequiresAuditedReveal { .. } => {
                temps_core::error_builder::forbidden()
                    .title(
                        "Secret environment variable must be revealed through the audited endpoint",
                    )
                    .detail(err.to_string())
                    .build()
            }
            EnvVarError::AmbiguousValue { .. } => temps_core::error_builder::conflict()
                .title("Environment variable value is ambiguous")
                .detail(err.to_string())
                .build(),
            EnvVarError::AlreadyExists { .. } => temps_core::error_builder::conflict()
                .title("Environment Variable Already Exists")
                .detail(err.to_string())
                .build(),
            EnvVarError::Other(msg) => temps_core::error_builder::internal_server_error()
                .detail(msg)
                .build(),
        }
    }
}

impl From<crate::services::secret_service::SecretError> for Problem {
    fn from(err: crate::services::secret_service::SecretError) -> Self {
        use crate::services::secret_service::SecretError;
        match err {
            SecretError::NotFound { .. } => temps_core::error_builder::not_found()
                .detail(err.to_string())
                .build(),
            SecretError::KeyAlreadyExists { .. } => temps_core::error_builder::conflict()
                .detail(err.to_string())
                .build(),
            SecretError::ValueTooLarge { .. } => temps_core::error_builder::bad_request()
                .detail(err.to_string())
                .build(),
            SecretError::InvalidKey { .. } => temps_core::error_builder::bad_request()
                .detail(err.to_string())
                .build(),
            SecretError::InvalidComposeService { .. } => temps_core::error_builder::bad_request()
                .detail(err.to_string())
                .build(),
            SecretError::EnvironmentNotFound { .. } => temps_core::error_builder::not_found()
                .detail(err.to_string())
                .build(),
            SecretError::DecryptionFailed { .. } => temps_core::error_builder::conflict()
                .title("Stored value cannot be read")
                .detail(err.to_string())
                .build(),
            SecretError::EncryptionFailed { .. }
            | SecretError::DatabaseConnection(_)
            | SecretError::Database(_) => temps_core::error_builder::internal_server_error()
                .detail(err.to_string())
                .build(),
        }
    }
}
