// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Order error-tracking releases the way a fix ships, for "resolved in a
//! release": a resolved issue reopens only for an event from the fix
//! release or a later one.
//!
//! Two releases compare, in this order of preference:
//! 1. by the creation time of the Temps deployment that carried each, when
//!    a deployment knows both (`ordered_by_deployment`);
//! 2. by semantic version, when both parse as `[package@]X.Y.Z[-pre]` with
//!    the same package (`package`, `semver`, `semver_pre`);
//! 3. by the time each was first seen (`released_at`, then `id`).
//!
//! A trigger fills the three ordering columns on insert, from the version
//! string and the project's deployments, so every path that registers a
//! release (event ingest, sessions, the deployment sync of "resolve in the
//! next release") gets them; existing rows are filled here.
//! `error_release_cmp(a, b)` returns -1, 0 or 1.
//!
//! `semver` is `{major, minor, patch, 1}` for a release and
//! `{major, minor, patch, 0}` for a pre-release, so `1.2.0-rc.1` sorts
//! before `1.2.0`. Pre-releases of one version compare by semantic version
//! precedence (`error_release_pre_cmp`): identifier by identifier, numbers
//! as numbers and below text, so `rc.2` sorts before `rc.10`.

use sea_orm_migration::prelude::*;
use sea_orm_migration::sea_orm::ConnectionTrait;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"ALTER TABLE error_releases
                     ADD COLUMN IF NOT EXISTS ordered_by_deployment boolean NOT NULL DEFAULT FALSE,
                     ADD COLUMN IF NOT EXISTS package text,
                     ADD COLUMN IF NOT EXISTS semver integer[],
                     ADD COLUMN IF NOT EXISTS semver_pre text;

                 CREATE OR REPLACE FUNCTION error_release_order_columns() RETURNS trigger
                 LANGUAGE plpgsql AS $$
                 DECLARE
                     parts text[];
                 BEGIN
                     parts := regexp_match(
                         NEW.version,
                         '^(?:(.+)@)?v?(\d{1,9})\.(\d{1,9})\.(\d{1,9})(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$'
                     );
                     IF parts IS NULL THEN
                         NEW.package := NULL;
                         NEW.semver := NULL;
                         NEW.semver_pre := NULL;
                     ELSE
                         NEW.package := parts[1];
                         NEW.semver := ARRAY[parts[2]::int, parts[3]::int, parts[4]::int,
                                             CASE WHEN parts[5] IS NULL THEN 1 ELSE 0 END];
                         NEW.semver_pre := parts[5];
                     END IF;
                     NEW.ordered_by_deployment := NEW.ordered_by_deployment OR EXISTS (
                         SELECT 1 FROM deployments d
                         WHERE d.project_id = NEW.project_id AND d.commit_sha = NEW.version);
                     RETURN NEW;
                 END $$;

                 DROP TRIGGER IF EXISTS error_release_order_columns ON error_releases;
                 CREATE TRIGGER error_release_order_columns
                     BEFORE INSERT OR UPDATE OF version ON error_releases
                     FOR EACH ROW EXECUTE FUNCTION error_release_order_columns();

                 CREATE OR REPLACE FUNCTION error_release_pre_cmp(a text, b text)
                 RETURNS integer LANGUAGE plpgsql IMMUTABLE AS $$
                 DECLARE
                     left_parts text[] := string_to_array(COALESCE(a, ''), '.');
                     right_parts text[] := string_to_array(COALESCE(b, ''), '.');
                     i integer := 1;
                     x text;
                     y text;
                 BEGIN
                     LOOP
                         x := left_parts[i];
                         y := right_parts[i];
                         IF x IS NULL AND y IS NULL THEN RETURN 0; END IF;
                         IF x IS NULL THEN RETURN -1; END IF;
                         IF y IS NULL THEN RETURN 1; END IF;
                         IF x ~ '^[0-9]+$' AND y ~ '^[0-9]+$' THEN
                             x := COALESCE(NULLIF(ltrim(x, '0'), ''), '0');
                             y := COALESCE(NULLIF(ltrim(y, '0'), ''), '0');
                             IF length(x) <> length(y) THEN
                                 RETURN CASE WHEN length(x) < length(y) THEN -1 ELSE 1 END;
                             END IF;
                             IF x <> y THEN
                                 RETURN CASE WHEN x COLLATE "C" < y COLLATE "C" THEN -1 ELSE 1 END;
                             END IF;
                         ELSIF x ~ '^[0-9]+$' THEN
                             RETURN -1;
                         ELSIF y ~ '^[0-9]+$' THEN
                             RETURN 1;
                         ELSIF x <> y THEN
                             RETURN CASE WHEN x COLLATE "C" < y COLLATE "C" THEN -1 ELSE 1 END;
                         END IF;
                         i := i + 1;
                     END LOOP;
                 END $$;

                 CREATE OR REPLACE FUNCTION error_release_cmp(a error_releases, b error_releases)
                 RETURNS integer LANGUAGE sql IMMUTABLE AS $$
                     SELECT CASE
                         WHEN a.id = b.id THEN 0
                         WHEN a.ordered_by_deployment AND b.ordered_by_deployment
                              OR a.semver IS NULL OR b.semver IS NULL
                              OR a.package IS DISTINCT FROM b.package
                              OR (a.semver = b.semver
                                  AND error_release_pre_cmp(a.semver_pre, b.semver_pre) = 0)
                             THEN CASE WHEN (a.released_at, a.id) < (b.released_at, b.id) THEN -1 ELSE 1 END
                         WHEN a.semver < b.semver THEN -1
                         WHEN a.semver > b.semver THEN 1
                         WHEN error_release_pre_cmp(a.semver_pre, b.semver_pre) < 0 THEN -1
                         ELSE 1
                     END
                 $$;

                 -- A release first seen before the first deployment of its
                 -- commit takes that deployment's time before it is marked
                 -- as ordered by it: once marked, nothing adopts it again.
                 UPDATE error_releases f SET (released_at, deployment_id) = (
                     SELECT d.created_at, d.id FROM deployments d
                     WHERE d.project_id = f.project_id AND d.commit_sha = f.version
                     ORDER BY d.created_at, d.id LIMIT 1)
                 WHERE EXISTS (SELECT 1 FROM deployments d
                               WHERE d.project_id = f.project_id AND d.commit_sha = f.version);

                 UPDATE error_releases SET version = version;"#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                "DROP FUNCTION IF EXISTS error_release_cmp(error_releases, error_releases);
                 DROP FUNCTION IF EXISTS error_release_pre_cmp(text, text);
                 DROP TRIGGER IF EXISTS error_release_order_columns ON error_releases;
                 DROP FUNCTION IF EXISTS error_release_order_columns();
                 ALTER TABLE error_releases
                     DROP COLUMN IF EXISTS ordered_by_deployment,
                     DROP COLUMN IF EXISTS package,
                     DROP COLUMN IF EXISTS semver,
                     DROP COLUMN IF EXISTS semver_pre;",
            )
            .await?;
        Ok(())
    }
}
