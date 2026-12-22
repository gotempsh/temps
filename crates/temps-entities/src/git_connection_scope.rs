// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Who may use a git connection (`git_provider_connections.scope`).
//!
//! Stored on the connection row so its owner can change it at runtime through
//! the API, with every change audit-logged. A GitHub App installation is the
//! organisation's, so it starts as [`GitConnectionScope::Team`]; a personal
//! access token or an OAuth grant acts as the person who connected it, so it
//! starts as [`GitConnectionScope::Personal`] and is only shared when its owner
//! chooses to.

use sea_orm::{DeriveActiveEnum, EnumIter};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Who may use a git connection.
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
pub enum GitConnectionScope {
    /// Only the person who connected it may use it. The default for a token
    /// or an OAuth grant, and for any row the scope cannot be inferred for.
    #[default]
    #[sea_orm(string_value = "personal")]
    Personal,
    /// Everyone on this Temps may use it, within their own permissions.
    #[sea_orm(string_value = "team")]
    Team,
}

impl GitConnectionScope {
    /// The scope a new connection starts with: shared when it is a GitHub App
    /// installation or has no owner, personal otherwise. The migration that
    /// added the column applies the same rule to existing rows.
    pub fn default_for(installation_id: Option<&str>, user_id: Option<i32>) -> Self {
        let is_app_installation = installation_id.is_some_and(|value| !value.trim().is_empty());
        if is_app_installation || user_id.is_none() {
            Self::Team
        } else {
            Self::Personal
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Personal => "personal",
            Self::Team => "team",
        }
    }
}

impl std::fmt::Display for GitConnectionScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_app_installation_or_an_ownerless_connection_starts_shared() {
        assert_eq!(
            GitConnectionScope::default_for(Some("123"), Some(4)),
            GitConnectionScope::Team
        );
        assert_eq!(
            GitConnectionScope::default_for(None, None),
            GitConnectionScope::Team
        );
    }

    #[test]
    fn a_token_starts_personal_and_a_blank_installation_is_not_an_app() {
        assert_eq!(
            GitConnectionScope::default_for(None, Some(4)),
            GitConnectionScope::Personal
        );
        assert_eq!(
            GitConnectionScope::default_for(Some("  "), Some(4)),
            GitConnectionScope::Personal
        );
    }
}
