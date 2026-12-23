// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting received mail past its domain's retention, unrouted-mail log
//! entries after 7 days and round-trip probes after a day.
//!
//! Deletes run in batches by primary key so one pass never holds a long lock
//! or loads more than a batch of IDs. The raw objects in S3 expire through
//! the bucket's own lifecycle rule, set to the same retention.

use std::sync::Arc;

use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseConnection, Statement};
use tracing::{debug, info};

use crate::error::InboundError;

const BATCH: i64 = 1000;
/// Upper bound of batches per table per run, so one run stays short.
const MAX_BATCHES: usize = 100;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionCounts {
    pub messages: u64,
    pub unrouted: u64,
    pub probes: u64,
}

pub struct RetentionService {
    db: Arc<DatabaseConnection>,
}

impl RetentionService {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    async fn batched(&self, sql: &str) -> Result<u64, InboundError> {
        let mut total = 0;
        for _ in 0..MAX_BATCHES {
            let result = self
                .db
                .execute(Statement::from_sql_and_values(
                    DatabaseBackend::Postgres,
                    sql,
                    [BATCH.into()],
                ))
                .await?;
            total += result.rows_affected();
            if result.rows_affected() < BATCH as u64 {
                break;
            }
        }
        Ok(total)
    }

    pub async fn run_once(&self) -> Result<RetentionCounts, InboundError> {
        let messages = self
            .batched(
                "DELETE FROM email_inbound_messages WHERE id IN (
                    SELECT m.id FROM email_inbound_messages m
                    JOIN email_inbound_domains d ON d.id = m.inbound_domain_id
                    WHERE m.received_at < now() - make_interval(days => d.retention_days)
                    LIMIT $1)",
            )
            .await?;
        let unrouted = self
            .batched(
                "DELETE FROM email_inbound_unrouted WHERE id IN (
                    SELECT id FROM email_inbound_unrouted
                    WHERE received_at < now() - interval '7 days' LIMIT $1)",
            )
            .await?;
        let probes = self
            .batched(
                "DELETE FROM email_inbound_probes WHERE id IN (
                    SELECT id FROM email_inbound_probes
                    WHERE created_at < now() - interval '1 day' LIMIT $1)",
            )
            .await?;
        let counts = RetentionCounts {
            messages,
            unrouted,
            probes,
        };
        if counts == RetentionCounts::default() {
            debug!("Inbound email retention: nothing to delete");
        } else {
            info!(
                messages,
                unrouted, probes, "Inbound email retention deleted expired rows"
            );
        }
        Ok(counts)
    }
}
