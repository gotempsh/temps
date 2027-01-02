// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Indexes behind `GET /operations`, which every open console tab polls.
//!
//! The feed (`temps-projects`, `services/operations.rs`) asks each of its
//! tables two questions: what is in flight, whatever its age, and what
//! finished recently, newest first. Without an index both read the whole
//! table, so the badge in the console header costs more with every
//! deployment and backup an account has ever made. The feed returns the same
//! rows without them, only slower, so they are built after boot and a failed
//! build never stops the server.
//!
//! A table that only ever holds a handful of rows per project
//! (`restore_runs`) has none.

use super::{build_index_with_retry, MaintenanceProgress, SchemaResult};
use temps_core::ServiceError;

struct FeedIndex {
    name: &'static str,
    table: &'static str,
    /// Everything after the table name in `CREATE INDEX`.
    definition: &'static str,
}

const INDEXES: &[FeedIndex] = &[
    // `project_id` and `state` are what the count of recent deployments
    // reads, so it never has to visit the wide deployment rows.
    FeedIndex {
        name: "idx_deployments_created_at",
        table: "deployments",
        definition: "(created_at DESC) INCLUDE (project_id, state)",
    },
    // The states are the active ones of `DEPLOYMENT_STATES` in the feed. A
    // query only uses a partial index whose condition covers its own, so a
    // state added there belongs here too, in an index with a new name; the
    // feed's plan test fails until it is.
    FeedIndex {
        name: "idx_deployments_in_flight",
        table: "deployments",
        definition: "(created_at DESC) WHERE state IN ('pending', 'creating', 'running', \
                     'in_progress', 'built', 'ready', 'deploying')",
    },
    FeedIndex {
        name: "idx_backups_started_at",
        table: "backups",
        definition: "(started_at DESC)",
    },
    FeedIndex {
        name: "idx_backups_in_flight",
        table: "backups",
        definition: "(started_at DESC) WHERE state IN ('pending', 'running')",
    },
    // Which services a backup came from, which decides who may see it. The
    // foreign key on its own has no index.
    FeedIndex {
        name: "idx_external_service_backups_backup_id",
        table: "external_service_backups",
        definition: "(backup_id)",
    },
    // In-flight autofix runs are found through `idx_agent_runs_status`.
    FeedIndex {
        name: "idx_agent_runs_autofix_created_at",
        table: "agent_runs",
        definition: "(created_at DESC) WHERE trigger_type = 'autofixer'",
    },
];

impl FeedIndex {
    fn create_sql(&self) -> String {
        format!(
            "CREATE INDEX CONCURRENTLY IF NOT EXISTS {} ON {} {}",
            self.name, self.table, self.definition
        )
    }
}

/// Builds every index, then reports the ones that failed together.
pub(super) async fn build<F>(
    connection: &mut sqlx::PgConnection,
    on_progress: &F,
) -> SchemaResult<()>
where
    F: Fn(MaintenanceProgress<'_>),
{
    let mut failures: Vec<String> = Vec::new();
    for index in INDEXES {
        let table_exists = sqlx::query_scalar::<_, bool>("SELECT to_regclass($1) IS NOT NULL")
            .bind(index.table)
            .fetch_one(&mut *connection)
            .await;
        match table_exists {
            Ok(true) => {}
            // A schema older than the table (a partially migrated database).
            Ok(false) => continue,
            Err(error) => {
                failures.push(format!(
                    "{} (checking {}): {error}",
                    index.name, index.table
                ));
                continue;
            }
        }
        on_progress(MaintenanceProgress::IndexStarted { name: index.name });
        let started = std::time::Instant::now();
        match build_index_with_retry(
            &mut *connection,
            index.name,
            index.table,
            &index.create_sql(),
            &format!("DROP INDEX CONCURRENTLY IF EXISTS {}", index.name),
        )
        .await
        {
            Ok(()) => on_progress(MaintenanceProgress::IndexFinished {
                name: index.name,
                elapsed: started.elapsed(),
            }),
            Err(message) => failures.push(message),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(ServiceError::Database(format!(
            "Failed to build {} operations feed index(es): {}",
            failures.len(),
            failures.join("; ")
        ))
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_build_without_blocking_writes_and_have_unique_names() {
        for index in INDEXES {
            let sql = index.create_sql();
            assert!(
                sql.starts_with("CREATE INDEX CONCURRENTLY IF NOT EXISTS "),
                "{sql}"
            );
        }
        let mut names: Vec<_> = INDEXES.iter().map(|index| index.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), INDEXES.len());
    }

    /// The indexes build on an existing database with rows in it, an invalid
    /// leftover of a cancelled build is replaced, and a second run is a no-op.
    #[tokio::test]
    async fn indexes_build_on_a_migrated_database_and_replace_an_invalid_one() -> anyhow::Result<()>
    {
        use sea_orm::ConnectionTrait;

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                println!("Skipping the operations feed index test: {error}");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let db = test_db.connection_arc();
        // What a cancelled concurrent build leaves behind.
        db.execute_unprepared(
            "CREATE INDEX idx_backups_started_at ON backups (started_at DESC); \
             UPDATE pg_index SET indisvalid = false \
             WHERE indexrelid = 'idx_backups_started_at'::regclass",
        )
        .await?;

        let mut connection = db.get_postgres_connection_pool().acquire().await?;
        for _ in 0..2 {
            build(&mut connection, &|_| {}).await?;
        }
        let valid: Vec<String> = sqlx::query_scalar(
            "SELECT indexrelid::regclass::text FROM pg_index \
             WHERE indisvalid AND indexrelid::regclass::text = ANY($1)",
        )
        .bind(INDEXES.iter().map(|i| i.name).collect::<Vec<_>>())
        .fetch_all(&mut *connection)
        .await?;
        assert_eq!(valid.len(), INDEXES.len(), "{valid:?}");
        Ok(())
    }
}
