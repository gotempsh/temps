// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Services whose creation never finished (#2503).
//!
//! A service row is inserted `pending` and initialized right after. Nothing
//! but that initialization moves it on, so a row still `pending` long after
//! it was inserted was left by a creation that no longer runs: a server
//! restart cut it off, or, before creation ran in a task of its own, the
//! client that asked for it went away. Such a row reserved its name for good
//! and said nothing about why.
//!
//! Such a row is marked `failed` with a message that says what happened and
//! what the operator can do: at startup, before any route serves, and then
//! every [`INTERRUPTED_CREATION_SWEEP_INTERVAL`]. A row counts only once it
//! is older than [`INTERRUPTED_AFTER`]: two Temps processes can share one
//! database (the proxy/console split), and a restart of one must not fail a
//! creation the other is still running. Nothing is deleted or retried on the
//! operator's behalf: Start finishes the creation (a missing container is
//! created by re-initialization), Delete frees the name and removes whatever
//! was left behind.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::external_services;
use tracing::{debug, error, info, warn};

use crate::services::{ExternalServiceError, ExternalServiceManager};

/// The status a service row is inserted with, before its initialization.
const PENDING_STATUS: &str = "pending";

/// What an interrupted creation is marked as.
const FAILED_STATUS: &str = "failed";

/// The message an interrupted creation carries, shown on the service page.
pub const INTERRUPTED_CREATION_MESSAGE: &str =
    "Creating this service was interrupted before it finished, so it may have no container \
     yet. Nothing was removed. Start the service to finish creating it, or delete it to free \
     its name and remove anything it left behind.";

/// The message an interrupted cluster creation carries. A failed cluster is
/// resumed with Retry, which Start refuses.
pub const INTERRUPTED_CLUSTER_CREATION_MESSAGE: &str =
    "Creating this cluster was interrupted before it finished, so some of its members may \
     not exist yet. Nothing was removed. Retry to finish creating it, or delete it to free \
     its name and remove anything it left behind.";

/// The topology whose interrupted creation is resumed with Retry.
const CLUSTER_TOPOLOGY: &str = "cluster";

/// How long a row may stay `pending` before its creation counts as
/// interrupted. It must be longer than any creation still running, in this
/// process or in another one sharing the database.
///
/// A cluster leaves `pending` (for `creating`) right after its row is
/// inserted. A standalone creation stays `pending` until its initialization
/// ends. Creating the container takes up to three attempts (a host port
/// taken between the check and the bind), and each attempt pulls the image
/// again: up to three pulls of at most 15 minutes each
/// (`PULL_ATTEMPT_TIMEOUT` in `temps_providers_core::utils`), about 45
/// minutes with the backoff between them. Three such attempts are about 2
/// hours 17 minutes; starting the container and waiting for it to become
/// healthy (two minutes at most for any engine) add a few minutes each, so
/// the worst case stays under two and a half hours. Six hours is more than
/// twice that, and a creation that really was cut off is still marked
/// within six hours and one [`INTERRUPTED_CREATION_SWEEP_INTERVAL`], with no
/// restart needed; until then it stays `pending` and can still be deleted.
pub const INTERRUPTED_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// How often the sweep runs after the one at startup. A creation cut off by
/// a restart is younger than [`INTERRUPTED_AFTER`] when the next process
/// starts, so only a later sweep can mark it. Two `UPDATE`s on the services
/// table, filtered by status: negligible at this interval.
pub const INTERRUPTED_CREATION_SWEEP_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Mark every service still `pending` that was created more than
/// [`INTERRUPTED_AFTER`] before `now` as `failed`, with
/// [`INTERRUPTED_CREATION_MESSAGE`], or [`INTERRUPTED_CLUSTER_CREATION_MESSAGE`]
/// for a cluster. Returns how many rows were marked.
///
/// Two `UPDATE`s, whatever the number of rows. A younger `pending` row is
/// left alone: its creation may still be running, here or in another process
/// sharing the database.
pub async fn fail_interrupted_creations(
    db: &DatabaseConnection,
    now: DateTime<Utc>,
) -> Result<u64, sea_orm::DbErr> {
    // Saturates instead of failing: a constant of six hours always fits.
    let min_age = chrono::Duration::from_std(INTERRUPTED_AFTER).unwrap_or(chrono::Duration::MAX);
    let cutoff = now
        .checked_sub_signed(min_age)
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    let standalone = mark_failed(
        db,
        cutoff,
        external_services::Column::Topology.ne(CLUSTER_TOPOLOGY),
        INTERRUPTED_CREATION_MESSAGE,
    )
    .await?;
    let clusters = mark_failed(
        db,
        cutoff,
        external_services::Column::Topology.eq(CLUSTER_TOPOLOGY),
        INTERRUPTED_CLUSTER_CREATION_MESSAGE,
    )
    .await?;
    Ok(standalone + clusters)
}

/// One `UPDATE` marking the unfinished creations `topology` selects failed
/// with `message`.
async fn mark_failed(
    db: &DatabaseConnection,
    cutoff: DateTime<Utc>,
    topology: sea_orm::sea_query::SimpleExpr,
    message: &str,
) -> Result<u64, sea_orm::DbErr> {
    let result = external_services::Entity::update_many()
        .col_expr(
            external_services::Column::Status,
            Expr::value(FAILED_STATUS),
        )
        .col_expr(
            external_services::Column::ErrorMessage,
            Expr::value(message),
        )
        .col_expr(
            external_services::Column::UpdatedAt,
            Expr::value(Utc::now()),
        )
        .filter(external_services::Column::Status.eq(PENDING_STATUS))
        .filter(external_services::Column::CreatedAt.lt(cutoff))
        .filter(topology)
        .exec(db)
        .await?;
    Ok(result.rows_affected)
}

impl ExternalServiceManager {
    /// Mark the creations left unfinished as failed (see the module docs).
    /// Safe at any time: only a row older than [`INTERRUPTED_AFTER`] counts,
    /// so a creation still running, in this process or another, is never
    /// among them.
    pub async fn fail_interrupted_creations(&self) -> Result<u64, ExternalServiceError> {
        let marked = fail_interrupted_creations(self.db.as_ref(), Utc::now()).await?;
        if marked > 0 {
            warn!(
                count = marked,
                min_age_secs = INTERRUPTED_AFTER.as_secs(),
                "Marked services whose creation was interrupted as failed; each can be \
                 started to finish its creation or deleted"
            );
        } else {
            debug!("No service creation was left unfinished");
        }
        Ok(marked)
    }

    /// Run [`Self::fail_interrupted_creations`] now, then every
    /// [`INTERRUPTED_CREATION_SWEEP_INTERVAL`] in the background, so a
    /// creation cut off by a restart is marked once it is old enough without
    /// waiting for another restart. A failed sweep is logged and retried at
    /// the next interval.
    pub async fn start_interrupted_creation_sweep(self: &Arc<Self>) {
        if let Err(error) = self.fail_interrupted_creations().await {
            error!(
                error = %error,
                "Could not mark services whose creation was interrupted as failed; retrying \
                 in the background"
            );
        }
        let manager = Arc::clone(self);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(INTERRUPTED_CREATION_SWEEP_INTERVAL);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick completes at once: the sweep above already ran.
            tick.tick().await;
            loop {
                tick.tick().await;
                if let Err(error) = manager.fail_interrupted_creations().await {
                    error!(
                        error = %error,
                        "Could not mark services whose creation was interrupted as failed; \
                         retrying at the next interval"
                    );
                }
            }
        });
        info!(
            interval_secs = INTERRUPTED_CREATION_SWEEP_INTERVAL.as_secs(),
            min_age_secs = INTERRUPTED_AFTER.as_secs(),
            "Sweeping services whose creation was interrupted"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use sea_orm::{ActiveModelTrait, Set};

    async fn test_database(name: &str) -> Option<temps_test_utils::TestDatabase> {
        match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => Some(db),
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping {name}: Docker unavailable: {error}");
                None
            }
            Err(error) => panic!("{name} database setup failed: {error}"),
        }
    }

    async fn insert_service(
        db: &DatabaseConnection,
        name: &str,
        status: &str,
        created_at: DateTime<Utc>,
    ) -> external_services::Model {
        insert_with_topology(db, name, status, created_at, "standalone").await
    }

    async fn insert_with_topology(
        db: &DatabaseConnection,
        name: &str,
        status: &str,
        created_at: DateTime<Utc>,
        topology: &str,
    ) -> external_services::Model {
        external_services::ActiveModel {
            name: Set(name.to_string()),
            service_type: Set("redis".to_string()),
            status: Set(status.to_string()),
            topology: Set(topology.to_string()),
            created_at: Set(created_at),
            updated_at: Set(created_at),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("insert a service row")
    }

    async fn reload(db: &DatabaseConnection, id: i32) -> external_services::Model {
        external_services::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("load the service row")
            .expect("the service row still exists: nothing is deleted")
    }

    /// The reported bug (#2503): a service whose creation was cut off stayed
    /// `pending` forever, with its name taken and nothing saying why. It is
    /// now `failed`, says what happened and what to do, and is not deleted.
    #[tokio::test]
    async fn a_creation_left_pending_is_marked_failed_with_a_way_out() {
        let Some(test_db) =
            test_database("a_creation_left_pending_is_marked_failed_with_a_way_out").await
        else {
            return;
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let stuck = insert_service(&db, "stuck-cache", "pending", long_ago(now)).await;

        let marked = fail_interrupted_creations(&db, now)
            .await
            .expect("the sweep runs");

        assert_eq!(marked, 1);
        let stuck = reload(&db, stuck.id).await;
        assert_eq!(stuck.status, "failed");
        let message = stuck.error_message.unwrap_or_default();
        assert!(message.contains("interrupted"), "{message}");
        assert!(
            message.contains("Start the service") && message.contains("delete it"),
            "the message names both ways out: {message}"
        );
    }

    /// A cluster whose creation was cut off before it reached `creating` is
    /// resumed with Retry, which Start refuses, so its message says Retry.
    #[tokio::test]
    async fn an_interrupted_cluster_creation_points_to_retry() {
        let Some(test_db) = test_database("an_interrupted_cluster_creation_points_to_retry").await
        else {
            return;
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let earlier = long_ago(now);
        let cluster = insert_with_topology(&db, "stuck-ha", "pending", earlier, "cluster").await;
        let standalone = insert_service(&db, "stuck-cache", "pending", earlier).await;

        let marked = fail_interrupted_creations(&db, now)
            .await
            .expect("the sweep runs");

        assert_eq!(marked, 2);
        let cluster = reload(&db, cluster.id).await;
        assert_eq!(cluster.status, "failed");
        assert_eq!(
            cluster.error_message.as_deref(),
            Some(INTERRUPTED_CLUSTER_CREATION_MESSAGE)
        );
        assert_eq!(
            reload(&db, standalone.id).await.error_message.as_deref(),
            Some(INTERRUPTED_CREATION_MESSAGE)
        );
    }

    /// Only an unfinished creation is touched: a service in any other state
    /// keeps it, however old.
    #[tokio::test]
    async fn the_sweep_leaves_every_other_service_alone() {
        let Some(test_db) = test_database("the_sweep_leaves_every_other_service_alone").await
        else {
            return;
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let earlier = long_ago(now);
        let running = insert_service(&db, "running-cache", "running", earlier).await;
        let stopped = insert_service(&db, "stopped-cache", "stopped", earlier).await;

        let marked = fail_interrupted_creations(&db, now)
            .await
            .expect("the sweep runs");

        assert_eq!(marked, 0);
        assert_eq!(reload(&db, running.id).await.status, "running");
        assert_eq!(reload(&db, stopped.id).await.status, "stopped");
    }

    /// Two Temps processes can share one database (the proxy/console split):
    /// a restart of one used to fail every `pending` row created before it
    /// started, a creation the other process was still running included. A
    /// row younger than `INTERRUPTED_AFTER` now survives the sweep, whoever
    /// inserted it, while an older one is failed.
    #[tokio::test]
    async fn a_recent_pending_creation_survives_while_an_old_one_is_failed() {
        let Some(test_db) =
            test_database("a_recent_pending_creation_survives_while_an_old_one_is_failed").await
        else {
            return;
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let old = insert_service(&db, "old-cache", "pending", long_ago(now)).await;
        // Started by another process three minutes ago and still pulling.
        let recent =
            insert_service(&db, "recent-cache", "pending", now - Duration::minutes(3)).await;
        // Just short of the minimum age: still a creation that may be running.
        let almost = insert_service(
            &db,
            "almost-cache",
            "pending",
            now - min_age() + Duration::minutes(1),
        )
        .await;

        let marked = fail_interrupted_creations(&db, now)
            .await
            .expect("the sweep runs");

        assert_eq!(marked, 1, "only the old creation is interrupted");
        assert_eq!(reload(&db, old.id).await.status, "failed");
        for survivor in [recent, almost] {
            let survivor = reload(&db, survivor.id).await;
            assert_eq!(survivor.status, "pending", "{}", survivor.name);
            assert_eq!(survivor.error_message, None, "{}", survivor.name);
        }
    }

    /// The minimum age is at least twice the longest normal creation: three
    /// container attempts, each pulling the image with all three of its
    /// 15-minute attempts.
    #[test]
    fn the_minimum_age_outlasts_the_longest_image_pull() {
        let longest_pulls = 3 * 3 * std::time::Duration::from_secs(15 * 60);
        assert!(INTERRUPTED_AFTER >= 2 * longest_pulls);
        assert!(INTERRUPTED_CREATION_SWEEP_INTERVAL < INTERRUPTED_AFTER);
    }

    fn min_age() -> Duration {
        Duration::from_std(INTERRUPTED_AFTER).expect("six hours fit a chrono duration")
    }

    /// A creation time old enough for the sweep to count the row.
    fn long_ago(now: DateTime<Utc>) -> DateTime<Utc> {
        now - min_age() - Duration::minutes(3)
    }
}
