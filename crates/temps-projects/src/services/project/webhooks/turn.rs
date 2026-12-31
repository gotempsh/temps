// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! One change of a project's webhooks at a time.
//!
//! A git save commits the project's new repository and then moves its webhooks
//! at the provider. Two overlapping saves that move a project away and back
//! would otherwise mix those calls: the second finds the first's old webhook
//! still installed, cannot install its own, and then the first removes it.

use std::time::Duration;

use sea_orm::{DatabaseBackend, DatabaseConnection};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

use super::*;

/// How long a change waits for the one before it. The provider calls of one
/// change are each bounded by the git client's own timeout.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// How often a waiting change looks again.
const RETRY_EVERY: Duration = Duration::from_millis(200);

/// How many webhook changes this process runs at once, and whether they also
/// exclude those of other processes.
///
/// A change holds one pooled connection for its lock and takes others, one at
/// a time, to do its work. Group repository changes hold up to half the pool
/// the same way and run git saves inside, so a quarter for these leaves both
/// room to finish. A pool of one or two has no connection to spare: there the
/// single permit keeps this process's changes apart without a database lock.
#[derive(Clone)]
pub(in crate::services::project) struct WebhookTurns {
    permits: Arc<Semaphore>,
    lock_in_database: bool,
}

impl WebhookTurns {
    pub(in crate::services::project) fn for_pool(db: &DatabaseConnection) -> Self {
        let connections = match db {
            DatabaseConnection::SqlxPostgresPoolConnection(_) => db
                .get_postgres_connection_pool()
                .options()
                .get_max_connections(),
            _ => 0,
        };
        let (permits, lock_in_database) = turns_for(connections);
        Self {
            permits: Arc::new(Semaphore::new(permits)),
            lock_in_database,
        }
    }
}

/// `(changes at once, whether each takes the database lock)` for a pool of
/// `max_connections`; zero for a connection that is not a Postgres pool.
fn turns_for(max_connections: u32) -> (usize, bool) {
    ((max_connections / 4).max(1) as usize, max_connections >= 3)
}

/// The right to change one project's webhooks. Dropping it gives it back, on
/// every path; [`Self::release`] does so without waiting for the pool.
pub(in crate::services::project) struct WebhookTurn {
    project_id: i32,
    lock: Option<DatabaseTransaction>,
    _permit: OwnedSemaphorePermit,
}

impl WebhookTurn {
    pub(in crate::services::project) async fn release(self) {
        let Some(lock) = self.lock else { return };
        // Nothing was written through it: this only releases the lock.
        if let Err(error) = lock.rollback().await {
            warn!(
                project_id = self.project_id,
                %error,
                "Releasing the webhook lock failed; it is released when the connection closes"
            );
        }
    }
}

impl ProjectService {
    /// Wait until no other change of `project_id`'s webhooks is running, in
    /// this process or another one on the same database.
    ///
    /// Taken before the save's transaction, not after it, so changes reach the
    /// provider in the order they were committed and each starts from what the
    /// one before it stored. The lock is a transaction-scoped advisory lock
    /// rather than the project's row lock, because it is held across provider
    /// calls and everything else that writes the project must not wait for
    /// those. It is retried, not waited for in the database, so a waiting
    /// change holds no connection.
    pub(in crate::services::project) async fn webhook_turn(
        &self,
        project_id: i32,
    ) -> Result<WebhookTurn, ProjectError> {
        let busy = || ProjectError::GitChangeInProgress {
            project_id,
            waited_seconds: LONGEST_WAIT.as_secs(),
        };
        let deadline = Instant::now() + LONGEST_WAIT;
        loop {
            let permits = self.webhook_turns.permits.clone();
            let permit = match tokio::time::timeout_at(deadline, permits.acquire_owned()).await {
                Ok(Ok(permit)) => permit,
                Ok(Err(_)) | Err(_) => return Err(busy()),
            };
            if !self.webhook_turns.lock_in_database {
                return Ok(WebhookTurn {
                    project_id,
                    lock: None,
                    _permit: permit,
                });
            }
            let txn = self.db.begin().await?;
            if try_lock_webhooks(&txn, project_id).await? {
                return Ok(WebhookTurn {
                    project_id,
                    lock: Some(txn),
                    _permit: permit,
                });
            }
            txn.rollback().await?;
            drop(permit);
            if Instant::now() + RETRY_EVERY >= deadline {
                return Err(busy());
            }
            tokio::time::sleep(RETRY_EVERY).await;
        }
    }
}

/// Scoped to the schema as well as the project, so two installations sharing a
/// database do not contend.
async fn try_lock_webhooks<C: ConnectionTrait>(
    conn: &C,
    project_id: i32,
) -> Result<bool, sea_orm::DbErr> {
    conn.query_one(Statement::from_sql_and_values(
        DatabaseBackend::Postgres,
        "SELECT pg_try_advisory_xact_lock(\
             hashtextextended(current_schema() || ':project_webhooks:' || $1::text, 0)\
         ) AS acquired",
        [project_id.into()],
    ))
    .await?
    .map_or(Ok(false), |row| row.try_get("", "acquired"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Together with the half of the pool group repository changes may hold,
    /// a connection is always left to do the work with.
    #[test]
    fn webhook_changes_leave_the_pool_room_to_finish() {
        assert_eq!(turns_for(0), (1, false));
        assert_eq!(turns_for(1), (1, false));
        assert_eq!(turns_for(2), (1, false));
        assert_eq!(turns_for(30), (7, true));
        for connections in 3..200 {
            let (turns, locked) = turns_for(connections);
            assert!(locked);
            let group_changes = (connections as usize / 2).max(1);
            assert!(turns + group_changes < connections as usize);
        }
    }
}
