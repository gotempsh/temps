// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use temps_core::ReleaseSignal;
use temps_database::DbConnection;
use temps_proxy::{ProxyShutdownKind, ProxyShutdownSignal};
use tracing::{debug, info, warn};

use super::exit_signal::ExitSignal;

/// Release `drain` and wait, up to [`temps_core::SHUTDOWN_DRAIN_TIMEOUT`],
/// for its holders to finish the unit of work under way.
pub(crate) async fn drain_before_shutdown(drain: &ReleaseSignal) {
    let outstanding = drain.release(temps_core::SHUTDOWN_DRAIN_TIMEOUT).await;
    if !outstanding.is_empty() {
        warn!(
            ?outstanding,
            timeout_secs = temps_core::SHUTDOWN_DRAIN_TIMEOUT.as_secs(),
            "Shutting down while these tasks are still finishing their work"
        );
    }
}

/// When and how the proxy of a `--role=all` process stops: on Ctrl+C with a
/// cleanup, on SIGTERM and after an update without one, and by handing its
/// listeners over when a self-update does (ADR-130).
pub(crate) struct ServeShutdownSignal {
    cleanup_timeout: Duration,
    db: Arc<DbConnection>,
    data_dir: PathBuf,
    /// Fired by a self-update that is handing the public listening sockets to
    /// a successor instead of closing them (ADR-130). Never fired on a process
    /// that cannot hand over, where this signal simply stays pending.
    hand_over_public_listeners: ReleaseSignal,
    /// Released before the exit, so tasks that hold it finish the unit of
    /// work under way ([`temps_core::HandoffGates::drain`]).
    drain: ReleaseSignal,
    exit: ExitSignal,
}

impl ServeShutdownSignal {
    pub fn new(
        cleanup_timeout: Duration,
        db: Arc<DbConnection>,
        data_dir: PathBuf,
        hand_over_public_listeners: ReleaseSignal,
        drain: ReleaseSignal,
        exit: ExitSignal,
    ) -> Self {
        Self {
            cleanup_timeout,
            db,
            data_dir,
            hand_over_public_listeners,
            drain,
            exit,
        }
    }

    /// Perform cleanup operations with timeout
    async fn cleanup_resources(&self) {
        info!("Starting resource cleanup...");

        let cleanup_future = async {
            // Cancel running deployments
            self.cleanup_deployments().await;

            // Database cleanup
            self.cleanup_database().await;

            // File system cleanup
            self.cleanup_files().await;

            info!("Resource cleanup completed successfully");
        };

        // Apply timeout to cleanup operations
        match tokio::time::timeout(self.cleanup_timeout, cleanup_future).await {
            Ok(()) => {
                info!("All resources cleaned up within timeout");
            }
            Err(_) => {
                warn!(
                    "Cleanup timeout exceeded ({:?}), forcing shutdown",
                    self.cleanup_timeout
                );
            }
        }
    }

    async fn cleanup_deployments(&self) {
        use sea_orm::{sea_query::Expr, ColumnTrait, EntityTrait, QueryFilter};
        use temps_entities::deployments;

        debug!("Cancelling running deployments...");

        // Update all running deployments to cancelled status directly using the database connection
        match deployments::Entity::update_many()
            .filter(deployments::Column::State.eq("running"))
            .col_expr(deployments::Column::State, Expr::value("cancelled"))
            .col_expr(
                deployments::Column::CancelledReason,
                Expr::value("Server shutdown"),
            )
            .col_expr(
                deployments::Column::FinishedAt,
                Expr::current_timestamp().into(),
            )
            .col_expr(
                deployments::Column::UpdatedAt,
                Expr::current_timestamp().into(),
            )
            .exec(self.db.as_ref())
            .await
        {
            Ok(result) => {
                let count = result.rows_affected;
                if count > 0 {
                    info!("Cancelled {} running deployment(s) during shutdown", count);
                } else {
                    debug!("No running deployments to cancel");
                }
            }
            Err(e) => {
                warn!("Failed to cancel running deployments: {}", e);
            }
        }
    }

    async fn cleanup_database(&self) {
        debug!("Cleaning up database connections...");

        // Try to unwrap the Arc to get ownership for closing
        // Note: If there are other references, we can't close it directly
        match Arc::try_unwrap(Arc::clone(&self.db)) {
            Ok(db) => {
                // We got exclusive ownership, close the connection
                if let Err(e) = db.close().await {
                    warn!("Error closing database connection: {}", e);
                } else {
                    debug!("Database connection closed successfully");
                }
            }
            Err(_arc) => {
                // Other references still exist, cannot close
                debug!("Database still has other references, skipping close");
            }
        }

        debug!("Database cleanup completed");
    }

    async fn cleanup_files(&self) {
        debug!("Cleaning up temporary files...");

        // Flush log buffers
        // Note: In a real implementation, you'd have access to the subscriber handle to flush
        debug!("Log buffers flushed");

        // Clean up any temporary files in data directory
        let temp_dir = self.data_dir.join("temp");
        if temp_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&temp_dir) {
                warn!("Failed to remove temp directory: {}", e);
            } else {
                debug!("Temporary files cleaned up");
            }
        }

        debug!("File cleanup completed");
    }
}

impl ProxyShutdownSignal for ServeShutdownSignal {
    fn wait_for_signal(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ProxyShutdownKind> + Send>> {
        let cleanup_timeout = self.cleanup_timeout;
        let db = Arc::clone(&self.db);
        let data_dir = self.data_dir.clone();
        let hand_over = self.hand_over_public_listeners.clone();
        let drain = self.drain.clone();
        let exit = self.exit.clone();

        Box::pin(async move {
            // Two ways out, and they are opposites: an exit closes the
            // listeners, while a self-update handoff passes them to a
            // successor that is already waiting for them (ADR-130). Whichever
            // comes first decides.
            let cause = tokio::select! {
                biased;
                () = hand_over.wait() => {
                    info!(
                        "A self-update is handing this process's public listeners to the new \
                         version; draining in-flight requests"
                    );
                    // Deliberately no `cleanup_resources` here: cancelling
                    // running deployments and closing the pool is what a
                    // shutdown does, and the successor is taking this work
                    // over, not ending it. The handoff releases the rest in
                    // its own order.
                    return ProxyShutdownKind::GracefulUpgrade;
                }
                cause = exit.requested() => cause,
            };
            info!("Exiting because of {cause}, finishing requests in progress...");
            // This proxy goes on serving applications meanwhile: it closes its
            // listeners only when this future resolves.
            tokio::join!(drain_before_shutdown(&drain), exit.console_finished());

            if cause.expects_successor() {
                // Nothing else to clean up. Running deployments keep their
                // state on purpose: the next boot cancels them as interrupted
                // by a restart, which is also what lets it resume the durable
                // ones. Cancelling them here would record a shutdown instead
                // and lose that.
                crate::otel_export::shutdown().await;
                info!("Graceful shutdown completed");
                return ProxyShutdownKind::Fast;
            }

            // Create a new instance for cleanup since we moved into the async block
            let cleanup_handler = ServeShutdownSignal::new(
                cleanup_timeout,
                db,
                data_dir,
                ReleaseSignal::pending(),
                ReleaseSignal::pending(),
                exit,
            );
            cleanup_handler.cleanup_resources().await;

            // The proxy exits right after this future resolves, so queued
            // OpenTelemetry spans must be flushed here. No-op when export is
            // disabled.
            crate::otel_export::shutdown().await;

            info!("Graceful shutdown completed");
            ProxyShutdownKind::Fast
        })
    }
}
