// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Settle which deployment token each project's deployments get, for the
//! tokens minted before `deployment_tokens.auto_injected` existed.

use crate::error::{SchemaError, SchemaResult};
use sea_orm::DatabaseConnection;

pub(super) async fn run(db: &DatabaseConnection) -> SchemaResult<()> {
    let summary = temps_migrations::settle_injected_deployment_tokens(db)
        .await
        .map_err(|source| SchemaError::InjectedTokenBackfill { source })?;
    if summary.tokens > 0 {
        tracing::info!(
            projects = summary.projects,
            tokens = summary.tokens,
            "Settled which existing deployment tokens are injected into deployments"
        );
    }
    Ok(())
}
