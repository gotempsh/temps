// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Writing the usage row of a request the gateway served, and settling the
//! budget held for it. Every route that calls a provider records through
//! here, so none can lose what a paid request cost.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use temps_core::retry::RetryConfig;
use tracing::error;

use crate::error::AiGatewayError;
use crate::services::budget_reservation::BudgetReservation;
use crate::services::usage_replay::{UsageEntry, UsageRecord};
use crate::services::UsageService;

/// Attempts at writing a reply's usage row, and the wait before the first
/// retry (doubled for each next one). A short outage of the database is
/// ridden out; a longer one is logged and its spend kept in the ledger.
const USAGE_WRITE_ATTEMPTS: u32 = 4;
const USAGE_WRITE_FIRST_RETRY: Duration = Duration::from_millis(250);

/// Write a reply's usage row and settle its budget hold at what it cost.
///
/// The reply is already paid for, so its spend must count even when the row
/// cannot be written: the write is retried with backoff, and if every attempt
/// fails the row is kept and written once the database is back (see
/// [`crate::services::usage_replay`]). Until then its cost counts against the
/// project's budget and the project's paid requests are refused, so the
/// project cannot spend past its budget while its rows are missing. That holds
/// for a request on the operator's key that held no budget as well: its row
/// would have counted, so its cost does.
///
/// A row whose own content the database can never store is not retried: it is
/// given up on at once, its cost still counted.
pub(crate) async fn record_usage(
    usage_service: &UsageService,
    reservation: Option<BudgetReservation>,
    entry: UsageEntry,
) {
    let mut record = UsageRecord::now(entry);
    let attempts = AtomicU32::new(0);
    let written = RetryConfig::new(USAGE_WRITE_ATTEMPTS)
        .with_base_delay(USAGE_WRITE_FIRST_RETRY)
        .with_max_delay(USAGE_WRITE_FIRST_RETRY * 8)
        .retry_if(
            || {
                // An attempt that failed may still have committed the row.
                let retried = attempts.fetch_add(1, Ordering::Relaxed) > 0;
                usage_service.write_record(&record, retried)
            },
            |write_error| !refused_for_good(write_error),
        )
        .await;
    let write_error = match written {
        Ok(cost) => {
            if let Some(reservation) = reservation {
                reservation.settle(cost);
            }
            return;
        }
        Err(write_error) => write_error,
    };
    // The row would have named the provider behind a route, and been priced as
    // that provider's: so is its cost, and it is not looked up again.
    record.entry.provider = usage_service
        .provider_name_for_route(&record.entry.provider)
        .await;
    let entry = &record.entry;
    let cost = usage_service
        .request_cost_microcents(
            &entry.provider,
            &entry.model,
            entry.input_tokens,
            entry.output_tokens,
            entry.cache,
        )
        .await;
    let spend = match reservation {
        Some(reservation) => Some(reservation.keep_unrecorded_at(cost, record.at)),
        None => usage_service.unrecorded_spend(&record, cost),
    };
    if refused_for_good(&write_error) {
        usage_service.give_up_unwritable(record, cost, spend, &write_error);
        return;
    }
    error!(
        project_id = ?entry.ai_context.project_id,
        token_id = ?entry.ai_context.token_id,
        user_id = ?entry.user_id,
        request_id = ?entry.ai_context.request_id,
        provider = entry.provider,
        model = entry.model,
        input_tokens = entry.input_tokens,
        output_tokens = entry.output_tokens,
        cost_microcents = cost,
        attempts = attempts.load(Ordering::Relaxed),
        error = %write_error,
        "Could not record AI usage; keeping it to write once the database is back, and pausing \
         the project's paid requests until then"
    );
    usage_service.keep_unwritten(record, cost, spend);
}

/// Whether the database refused a row for what the row itself holds (SQLSTATE
/// class 22, data exception: a value too long for its column, text it cannot
/// encode, a number out of range). Such a row is refused however often it is
/// written. Any other failure, a violated constraint included, can end: the
/// database comes back, or its schema is repaired.
pub(crate) fn refused_for_good(error: &AiGatewayError) -> bool {
    use sea_orm::{sqlx::Error as SqlxError, DbErr, RuntimeErr};
    match error {
        AiGatewayError::Database(
            DbErr::Exec(RuntimeErr::SqlxError(SqlxError::Database(error)))
            | DbErr::Query(RuntimeErr::SqlxError(SqlxError::Database(error))),
        ) => error.code().is_some_and(|code| code.starts_with("22")),
        _ => false,
    }
}
