// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Passkeys (WebAuthn credentials) as a second factor.
//!
//! - `user_passkeys` holds one row per registered credential. A user may have
//!   several. `credential` is the relying-party record of the credential (its
//!   public key, signature counter and backup flags); it holds no secret, the
//!   private key never leaves the authenticator. `credential_id` is unique
//!   across the instance so one authenticator credential can never be bound
//!   to two accounts.
//! - `user_passkey_ceremonies` holds the server side of an in-flight WebAuthn
//!   ceremony (the challenge and what it was issued for) between its "begin"
//!   and "finish" requests. It is keyed by the session that started it, at
//!   most one per purpose, so the table is bounded by the number of sessions
//!   and a ceremony is discarded with its session.
//!
//! Both tables are additive and start empty, so an older binary running
//! during a rolling upgrade is unaffected: it never reads them, and no
//! existing row changes meaning.

use sea_orm_migration::prelude::*;

const UP_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS user_passkeys (
    id SERIAL PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    credential_id TEXT NOT NULL,
    credential TEXT NOT NULL,
    user_handle UUID NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ
);

CREATE UNIQUE INDEX IF NOT EXISTS user_passkeys_credential_id_key
    ON user_passkeys (credential_id);

CREATE INDEX IF NOT EXISTS user_passkeys_user_id_idx
    ON user_passkeys (user_id);

CREATE TABLE IF NOT EXISTS user_passkey_ceremonies (
    id SERIAL PRIMARY KEY,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    session_id INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    purpose TEXT NOT NULL,
    state TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE UNIQUE INDEX IF NOT EXISTS user_passkey_ceremonies_session_purpose_key
    ON user_passkey_ceremonies (session_id, purpose);
"#;

const DOWN_SQL: &str = r#"
DROP TABLE IF EXISTS user_passkey_ceremonies;
DROP TABLE IF EXISTS user_passkeys;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP_SQL).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DOWN_SQL)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{DOWN_SQL, UP_SQL};

    #[test]
    fn passkeys_and_ceremonies_follow_their_user() {
        assert_eq!(
            UP_SQL
                .matches("REFERENCES users(id) ON DELETE CASCADE")
                .count(),
            2,
            "deleting a user must not leave orphaned passkeys or ceremonies"
        );
    }

    #[test]
    fn a_ceremony_is_discarded_with_the_session_that_started_it() {
        assert!(
            UP_SQL.contains("REFERENCES sessions(id) ON DELETE CASCADE"),
            "a consumed or revoked session must take its pending ceremony with it"
        );
    }

    #[test]
    fn one_credential_cannot_be_bound_twice() {
        assert!(UP_SQL.contains(
            "CREATE UNIQUE INDEX IF NOT EXISTS user_passkeys_credential_id_key\n    ON user_passkeys (credential_id)"
        ));
    }

    #[test]
    fn a_session_holds_at_most_one_ceremony_per_purpose() {
        assert!(UP_SQL.contains(
            "CREATE UNIQUE INDEX IF NOT EXISTS user_passkey_ceremonies_session_purpose_key\n    ON user_passkey_ceremonies (session_id, purpose)"
        ));
    }

    #[test]
    fn up_is_idempotent_and_down_reverses_it() {
        assert!(UP_SQL.contains("CREATE TABLE IF NOT EXISTS user_passkeys"));
        assert!(UP_SQL.contains("CREATE TABLE IF NOT EXISTS user_passkey_ceremonies"));
        assert!(DOWN_SQL.contains("DROP TABLE IF EXISTS user_passkey_ceremonies"));
        assert!(DOWN_SQL.contains("DROP TABLE IF EXISTS user_passkeys"));
    }
}
