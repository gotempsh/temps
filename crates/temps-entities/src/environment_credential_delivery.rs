// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! How an environment's deployments receive credentials (ADR-137).
//!
//! Stored on the environment row (`environments.credential_delivery`), not
//! read from an environment variable, so an operator moves one environment
//! at a time through the API, every change is audit-logged, and it is
//! undone with one more write.
//!
//! - [`EnvironmentCredentialDelivery::Env`]: every variable is part of the
//!   container's configured environment, exactly as before the column.
//! - [`EnvironmentCredentialDelivery::File`]: variables that hold a
//!   credential are files under `/run/secrets` and are absent from the
//!   configured environment, so reading the container's configuration
//!   (`docker inspect`) shows none of them.

use sea_orm::{DeriveActiveEnum, EnumIter};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Serialize,
    Deserialize,
    ToSchema,
    DeriveActiveEnum,
    EnumIter,
    Default,
)]
#[sea_orm(rs_type = "String", db_type = "Text")]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentCredentialDelivery {
    /// Variables in the container's configured environment (the default).
    #[default]
    #[sea_orm(string_value = "env")]
    Env,
    /// Credential-like variables only as files under `/run/secrets`.
    #[sea_orm(string_value = "file")]
    File,
}

impl EnvironmentCredentialDelivery {
    pub fn as_str(&self) -> &'static str {
        match self {
            EnvironmentCredentialDelivery::Env => "env",
            EnvironmentCredentialDelivery::File => "file",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_serialise_as_their_column_values() {
        for mode in [
            EnvironmentCredentialDelivery::Env,
            EnvironmentCredentialDelivery::File,
        ] {
            assert_eq!(
                serde_json::to_string(&mode).unwrap(),
                format!("\"{}\"", mode.as_str())
            );
        }
        assert_eq!(
            EnvironmentCredentialDelivery::default(),
            EnvironmentCredentialDelivery::Env
        );
    }

    #[test]
    fn an_unknown_mode_is_not_accepted() {
        assert!(serde_json::from_str::<EnvironmentCredentialDelivery>("\"wrapper\"").is_err());
    }
}
