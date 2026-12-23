// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Services whose creation never finished (#2503).
//!
//! A service row is inserted `pending` and initialized right after. Nothing
//! but that initialization moves it on, so a row still `pending` when this
//! process starts was left by a creation that no longer runs: a server
//! restart cut it off, or, before creation ran in a task of its own, the
//! client that asked for it went away. Such a row reserved its name for good
//! and said nothing about why.
//!
//! At startup, before any route serves, every such row is marked `failed`
//! with a message that says what happened and what the operator can do.
//! Nothing is deleted or retried on their behalf: Start finishes the
//! creation (a missing container is created by re-initialization), Delete
//! frees the name and removes whatever was left behind.

use chrono::{DateTime, Utc};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use temps_entities::external_services;
use tracing::{info, warn};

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

/// Mark every service still `pending` that was created before `cutoff` as
/// `failed`, with [`INTERRUPTED_CREATION_MESSAGE`], or
/// [`INTERRUPTED_CLUSTER_CREATION_MESSAGE`] for a cluster. Returns how many
/// rows were marked.
///
/// Two `UPDATE`s, whatever the number of rows. `cutoff` must be a time no
/// creation of this process started before: rows inserted after it belong
/// to a creation that may still be running.
pub async fn fail_interrupted_creations(
    db: &DatabaseConnection,
    cutoff: DateTime<Utc>,
) -> Result<u64, sea_orm::DbErr> {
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
    /// Mark the creations a previous run of this process left unfinished as
    /// failed (see the module docs). Called once at startup, before routes
    /// serve, so no creation of this process can be running yet.
    pub async fn fail_interrupted_creations(&self) -> Result<u64, ExternalServiceError> {
        let marked = fail_interrupted_creations(self.db.as_ref(), Utc::now()).await?;
        if marked > 0 {
            warn!(
                count = marked,
                "Marked services whose creation was interrupted as failed; each can be \
                 started to finish its creation or deleted"
            );
        } else {
            info!("No service creation was left unfinished by a previous run");
        }
        Ok(marked)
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
        let started = Utc::now();
        let stuck = insert_service(
            &db,
            "stuck-cache",
            "pending",
            started - Duration::minutes(3),
        )
        .await;

        let marked = fail_interrupted_creations(&db, started)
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
        let started = Utc::now();
        let earlier = started - Duration::minutes(3);
        let cluster = insert_with_topology(&db, "stuck-ha", "pending", earlier, "cluster").await;
        let standalone = insert_service(&db, "stuck-cache", "pending", earlier).await;

        let marked = fail_interrupted_creations(&db, started)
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
    /// keeps it, and a `pending` row created after the cutoff belongs to a
    /// creation that may still be running.
    #[tokio::test]
    async fn the_sweep_leaves_every_other_service_alone() {
        let Some(test_db) = test_database("the_sweep_leaves_every_other_service_alone").await
        else {
            return;
        };
        let db = test_db.connection_arc();
        let cutoff = Utc::now();
        let earlier = cutoff - Duration::minutes(10);
        let running = insert_service(&db, "running-cache", "running", earlier).await;
        let stopped = insert_service(&db, "stopped-cache", "stopped", earlier).await;
        let creating =
            insert_service(&db, "new-cache", "pending", cutoff + Duration::seconds(1)).await;

        let marked = fail_interrupted_creations(&db, cutoff)
            .await
            .expect("the sweep runs");

        assert_eq!(marked, 0);
        assert_eq!(reload(&db, running.id).await.status, "running");
        assert_eq!(reload(&db, stopped.id).await.status, "stopped");
        let creating = reload(&db, creating.id).await;
        assert_eq!(creating.status, "pending");
        assert_eq!(creating.error_message, None);
    }
}
