// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Which parts of a sandbox's preview are reachable without a credential.
//!
//! `sandboxes.preview_access` gates a preview as a whole, which is the right
//! default and also why a caller that holds no cookie and cannot sign in — a
//! provider calling back, a script, another service — cannot reach a gated
//! sandbox at all. This column carves named exceptions out of that gate, one
//! rule per port:
//!
//! ```json
//! {"rules":[{"port":3000,"paths":["/api/hook"]},{"port":8080}]}
//! ```
//!
//! A rule with `paths` opens only those paths on that port (an exact path, or
//! a prefix written `/api/events/*`); a rule without `paths` opens the whole
//! port. See `temps_workload::SandboxPublicAccess`, which validates and
//! enforces it.
//!
//! Existing sandboxes, and new ones that do not ask for any, get
//! `{"rules":[]}`: nothing is public and the access mode decides every
//! request, exactly as it did before this column existed. So the migration
//! changes no behaviour and needs no backfill.
//!
//! The CHECK keeps the column an object with an array of rules and bounds
//! that array; the rules themselves are validated by the API, which is the
//! only writer. `down` drops both, losing only rules the previous binary
//! could not enforce anyway — it would re-gate those paths, never open one.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

pub const UP_SQL: &str = r#"
ALTER TABLE sandboxes
    ADD COLUMN IF NOT EXISTS public_access JSONB NOT NULL
        DEFAULT '{"rules":[]}'::jsonb;
ALTER TABLE sandboxes DROP CONSTRAINT IF EXISTS sandboxes_public_access_valid;
ALTER TABLE sandboxes
    ADD CONSTRAINT sandboxes_public_access_valid
        CHECK (
            jsonb_typeof(public_access) = 'object'
            -- The key must be present, not merely an array when it is:
            -- `->` on a missing key is NULL, and a CHECK that evaluates to
            -- NULL is satisfied, so `{}` would otherwise be storable.
            AND public_access ? 'rules'
            AND jsonb_typeof(public_access->'rules') = 'array'
            AND jsonb_array_length(public_access->'rules') <= 20
        );
"#;

pub const DOWN_SQL: &str = r#"
ALTER TABLE sandboxes
    DROP CONSTRAINT IF EXISTS sandboxes_public_access_valid,
    DROP COLUMN IF EXISTS public_access;
"#;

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
    use super::*;
    use sea_orm::{ConnectionTrait, Database, DatabaseBackend, Statement};
    use temps_test_containers::TestContainerExt;
    use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

    #[test]
    fn up_defaults_every_sandbox_to_nothing_public() {
        for fragment in [
            "ADD COLUMN IF NOT EXISTS public_access JSONB NOT NULL",
            r#"DEFAULT '{"rules":[]}'::jsonb"#,
            "ADD CONSTRAINT sandboxes_public_access_valid",
            "public_access ? 'rules'",
            "jsonb_typeof(public_access->'rules') = 'array'",
            "jsonb_array_length(public_access->'rules') <= 20",
        ] {
            assert!(UP_SQL.contains(fragment), "up is missing `{fragment}`");
        }
    }

    /// The database's bound and the API's must agree, or a list the API
    /// accepts is refused by the CHECK (or the reverse).
    #[test]
    fn the_check_matches_the_bound_the_api_enforces() {
        assert!(UP_SQL.contains(&format!(
            "jsonb_array_length(public_access->'rules') <= {}",
            temps_workload::MAX_PUBLIC_RULES
        )));
    }

    #[test]
    fn down_drops_the_column_and_its_constraint() {
        assert!(DOWN_SQL.contains("DROP COLUMN IF EXISTS public_access"));
        assert!(DOWN_SQL.contains("DROP CONSTRAINT IF EXISTS sandboxes_public_access_valid"));
    }

    #[test]
    fn is_registered() {
        let names: Vec<String> = crate::migration::Migrator::migrations()
            .into_iter()
            .map(|m| m.name().to_string())
            .collect();
        assert!(names
            .iter()
            .any(|n| n == "m20261210_000003_sandbox_public_access"));
    }

    /// A Postgres to run the migration against: a scratch schema on
    /// `TEMPS_TEST_DATABASE_URL` when one is configured, otherwise a
    /// throwaway container. `Ok(None)` means neither is available and the
    /// test has nothing to run against.
    async fn scratch_postgres() -> Result<
        Option<(
            sea_orm::DatabaseConnection,
            Option<testcontainers::ContainerAsync<GenericImage>>,
        )>,
        Box<dyn std::error::Error>,
    > {
        #[allow(
            clippy::disallowed_methods,
            reason = "test-only: the database a developer or CI points the suite at"
        )]
        let external = std::env::var("TEMPS_TEST_DATABASE_URL")
            .ok()
            .filter(|url| !url.trim().is_empty());
        if let Some(url) = external {
            // Its own schema, so the stand-in `sandboxes` table below can
            // never be confused with the real one on a shared server. The
            // search path goes on the connection options, not a `SET`: the
            // pool opens more than one connection and a `SET` would only
            // reach whichever served it.
            let schema = format!(
                "public_access_mig_{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_nanos()
            );
            let setup = Database::connect(url.clone()).await?;
            setup
                .execute_unprepared(&format!("CREATE SCHEMA {schema}"))
                .await?;
            setup.close().await?;
            let mut options = sea_orm::ConnectOptions::new(url);
            options.set_schema_search_path(schema);
            return Ok(Some((Database::connect(options).await?, None)));
        }
        let Ok(docker) = bollard::Docker::connect_with_local_defaults() else {
            eprintln!("No Postgres available; skipping sandbox public access migration test");
            return Ok(None);
        };
        if docker.ping().await.is_err() {
            eprintln!("No Postgres available; skipping sandbox public access migration test");
            return Ok(None);
        }
        let request = GenericImage::new("postgres", "17-alpine")
            .with_wait_for(WaitFor::message_on_stderr(
                "database system is ready to accept connections",
            ))
            .with_env_var("POSTGRES_PASSWORD", "public-access-test")
            .with_test_labels();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        let requested_port = listener.local_addr()?.port();
        drop(listener);
        let container = request
            .with_mapped_port(
                requested_port,
                testcontainers::core::ContainerPort::Tcp(5432),
            )
            .start()
            .await?;
        let port = container.get_host_port_ipv4(5432).await?;
        let db = Database::connect(format!(
            "postgres://postgres:public-access-test@127.0.0.1:{port}/postgres"
        ))
        .await?;
        Ok(Some((db, Some(container))))
    }

    async fn public_access_of(
        db: &sea_orm::DatabaseConnection,
        id: i32,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!("SELECT public_access::text AS value FROM sandboxes WHERE id = {id}"),
            ))
            .await?
            .ok_or_else(|| format!("sandbox {id} missing after migration"))?;
        Ok(row.try_get::<String>("", "value")?)
    }

    async fn column_exists(
        db: &sea_orm::DatabaseConnection,
        column: &str,
    ) -> Result<bool, Box<dyn std::error::Error>> {
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    // Scoped to this connection's schema: on a shared
                    // server another schema's `sandboxes` would answer too.
                    "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
                     WHERE table_schema = current_schema() \
                     AND table_name = 'sandboxes' \
                     AND column_name = '{column}') AS present"
                ),
            ))
            .await?
            .ok_or("information_schema returned nothing")?;
        Ok(row.try_get::<bool>("", "present")?)
    }

    #[tokio::test]
    async fn existing_rows_get_nothing_public_and_the_check_holds(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Some((db, _container)) = scratch_postgres().await? else {
            return Ok(());
        };
        // The table as it stands before this migration, with one row on it.
        db.execute_unprepared(
            "CREATE TABLE sandboxes(
                id INTEGER PRIMARY KEY,
                preview_access TEXT NOT NULL DEFAULT 'temps_login');
             INSERT INTO sandboxes(id) VALUES (1);",
        )
        .await?;
        let manager = SchemaManager::new(&db);
        Migration.up(&manager).await?;

        // An existing sandbox has nothing public: the access mode still
        // decides every request, exactly as before the column existed.
        assert_eq!(public_access_of(&db, 1).await?, r#"{"rules": []}"#);
        // And so does a new one, from the column default.
        db.execute_unprepared("INSERT INTO sandboxes(id) VALUES (2)")
            .await?;
        assert_eq!(public_access_of(&db, 2).await?, r#"{"rules": []}"#);

        // A real rule list is accepted.
        db.execute_unprepared(
            r#"UPDATE sandboxes SET public_access =
                '{"rules":[{"port":3000,"paths":["/api/hook"]},{"port":8080}]}'::jsonb
               WHERE id = 1"#,
        )
        .await?;
        assert!(public_access_of(&db, 1).await?.contains("/api/hook"));

        // The CHECK refuses anything that is not an object with an array of
        // rules, and bounds that array: the API is the only writer, but the
        // database does not take its word for the shape.
        for refused in [
            "'[]'::jsonb",
            "'null'::jsonb",
            r#"'{"rules":{}}'::jsonb"#,
            r#"'{"rules":"all"}'::jsonb"#,
            "'{}'::jsonb",
        ] {
            assert!(
                db.execute_unprepared(&format!(
                    "UPDATE sandboxes SET public_access = {refused} WHERE id = 2"
                ))
                .await
                .is_err(),
                "{refused} must be refused"
            );
        }
        let too_many = (0..=temps_workload::MAX_PUBLIC_RULES)
            .map(|i| format!(r#"{{"port":{}}}"#, 3000 + i))
            .collect::<Vec<_>>()
            .join(",");
        assert!(
            db.execute_unprepared(&format!(
                r#"UPDATE sandboxes SET public_access = '{{"rules":[{too_many}]}}'::jsonb
                   WHERE id = 2"#
            ))
            .await
            .is_err(),
            "more rules than the bound must be refused"
        );

        // `down` removes the column and its constraint; `up` again restores
        // both, and every row is back to nothing public.
        Migration.down(&manager).await?;
        assert!(!column_exists(&db, "public_access").await?);
        Migration.up(&manager).await?;
        assert!(column_exists(&db, "public_access").await?);
        assert_eq!(public_access_of(&db, 1).await?, r#"{"rules": []}"#);

        db.close().await?;
        Ok(())
    }
}
