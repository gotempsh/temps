// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Let a provider stop a sign-in from gaining privileged access by itself.
//!
//! `oidc_providers.confirm_privileged_roles`: when true, a sign-in whose
//! claims resolve to a privileged role the account does not already hold
//! gets the provider's unprivileged role instead, and the request waits in
//! `sso_role_elevations` for an administrator to confirm it; and the sign-in
//! does not link by email into an account that holds a privileged role
//! until that account allows it. The column defaults to false so every
//! existing provider keeps granting what its claims say and linking as it
//! did; providers created through the API afterwards default to true
//! (`CreateOidcProviderRequest`).
//!
//! `sso_role_elevations` holds at most one open request per user, replaced by
//! the user's next sign-in and removed when it is confirmed, dismissed, or a
//! sign-in no longer asks for it. `request_id` names the request to the
//! administrator deciding it, so a decision never applies to a request that
//! replaced the one they saw. Both tables it references are small (one
//! row per console account, one per provider), so the foreign keys and the
//! primary key are built inline.
//!
//! The previous binary reads neither, so while it runs against this schema it
//! grants a privileged role straight from the claims, whatever the column says.
//! `down` drops both, losing the open requests and which providers had the
//! switch on. Temps never runs it; see ADR-138 "Rolling back".

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const UP: &str = "
ALTER TABLE oidc_providers
    ADD COLUMN IF NOT EXISTS confirm_privileged_roles boolean NOT NULL DEFAULT false;
CREATE TABLE IF NOT EXISTS sso_role_elevations (
    user_id integer PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    request_id uuid NOT NULL DEFAULT gen_random_uuid(),
    provider_id integer NOT NULL REFERENCES oidc_providers(id) ON DELETE CASCADE,
    requested_role text NOT NULL,
    granted_role text NOT NULL,
    requested_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS sso_role_elevations_requested_at
    ON sso_role_elevations (requested_at DESC);
";

const DOWN: &str = "
DROP TABLE IF EXISTS sso_role_elevations;
ALTER TABLE oidc_providers DROP COLUMN IF EXISTS confirm_privileged_roles;
";

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(UP).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager.get_connection().execute_unprepared(DOWN).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

    /// An existing provider keeps granting what its claims say: the new
    /// column is false on every row that was there before the upgrade.
    #[tokio::test]
    async fn existing_providers_keep_their_behaviour_and_down_restores_the_shape() {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping sso_role_elevations migration: database unavailable");
            return;
        }
        let test = temps_test_utils::TestDatabase::new().await.unwrap();
        let db = test.connection_arc();
        db.execute_unprepared(
            "CREATE TABLE oidc_providers(id integer PRIMARY KEY);
             CREATE TABLE users(id integer PRIMARY KEY);
             INSERT INTO oidc_providers VALUES (1), (2);
             INSERT INTO users VALUES (10);",
        )
        .await
        .unwrap();

        let manager = SchemaManager::new(db.as_ref());
        Migration.up(&manager).await.unwrap();
        // Idempotent.
        Migration.up(&manager).await.unwrap();

        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(*) FILTER (WHERE confirm_privileged_roles) AS on_count, \
                 count(*) AS total FROM oidc_providers",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.try_get::<i64>("", "on_count").unwrap(), 0);
        assert_eq!(row.try_get::<i64>("", "total").unwrap(), 2);

        db.execute_unprepared(
            "INSERT INTO sso_role_elevations (user_id, provider_id, requested_role, granted_role) \
             VALUES (10, 1, 'admin', 'user')",
        )
        .await
        .unwrap();
        // Every request is named, so a decision can say which one it is for.
        let named = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT count(request_id) AS named FROM sso_role_elevations",
            ))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(named.try_get::<i64>("", "named").unwrap(), 1);
        // One open request per user.
        assert!(db
            .execute_unprepared(
                "INSERT INTO sso_role_elevations (user_id, provider_id, requested_role, granted_role) \
                 VALUES (10, 2, 'admin', 'user')",
            )
            .await
            .is_err());

        Migration.down(&manager).await.unwrap();
        assert!(!manager.has_table("sso_role_elevations").await.unwrap());
        assert!(!manager
            .has_column("oidc_providers", "confirm_privileged_roles")
            .await
            .unwrap());
    }
}
