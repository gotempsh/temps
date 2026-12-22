// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The audit log as JSON Lines, with its chain.
//!
//! A `header`, then every row without a link, then every link in order with
//! its row, then a `trailer`. An export without a trailer was cut short. The
//! exported fields are the hashed ones, as the text that was hashed, so the
//! chain can be recomputed from the file alone.
//!
//! Retention may merge entries while an export runs. The merged run is then
//! exported too, although lines above it already cover its beginning: its seal
//! is over the whole run, so it cannot be cut. A reader counts what is new.
//!
//! Rows are read in batches bounded by count and by payload size, one batch at
//! a time as the client takes them. No connection is held in between, so a
//! slow client costs one batch of memory and nothing else.

use super::encoding::timestamp;
use super::verify::{linked_rows_sql, LinkedRow, Position, RowState, LINKS_AFTER_SQL};
use super::{statement, ChainError, ChainService, StoredRow, KIND_EXPIRED};
use bytes::Bytes;
use chrono::Utc;
use futures::Stream;
use sea_orm::{DbErr, FromQueryResult, QueryResult};
use serde::Serialize;
use std::sync::Arc;

/// Names the format in the header line, with [`EXPORT_VERSION`].
pub const EXPORT_FORMAT: &str = "temps-audit-export";
const EXPORT_VERSION: u32 = 1;

/// Rows per batch.
const EXPORT_BATCH_ROWS: i64 = 200;
/// Payload bytes per batch. One larger row still goes out, alone.
const EXPORT_BATCH_BYTES: i64 = 4 * 1024 * 1024;

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line<'a> {
    Header {
        format: &'static str,
        version: u32,
        exported_at: String,
        chain_started_at: String,
        /// Rows up to this id were written before the chain began.
        predates_max_id: i32,
    },
    /// A row no entry covers.
    UnchainedRow {
        /// `false` means it should have been covered: verification reports it.
        predates_chain: bool,
        row: Row<'a>,
    },
    Entry {
        version: i16,
        seq: i64,
        prev_hash: String,
        hash: String,
        seal: String,
        content_hash: Option<String>,
        audit_log_id: Option<i32>,
        user_id: Option<i32>,
        operation_type: &'a str,
        audit_date: String,
        sealed_at: String,
        row_state: &'static str,
        row: Option<Row<'a>>,
    },
    /// Entries whose rows retention removed.
    Expired {
        version: i16,
        seq: i64,
        last_seq: i64,
        prev_hash: String,
        hash: String,
        seal: String,
        operation_type: &'a str,
        audit_date: String,
        sealed_at: String,
    },
    Trailer {
        /// Lines before this one, the header included.
        lines: u64,
        head_seq: i64,
        head_hash: String,
        /// Rows written and not linked when the export ended. They are not in
        /// this file; the next export has them.
        pending: i64,
    },
}

#[derive(Serialize)]
struct Row<'a> {
    id: i32,
    operation_type: &'a str,
    user_id: Option<i32>,
    user_agent: &'a str,
    ip_address: Option<&'a str>,
    audit_date: String,
    created_at: String,
    /// The stored payload, byte for byte: a string, because parsing and
    /// printing JSON again would not give the bytes that were hashed.
    data: &'a str,
}

impl<'a> Row<'a> {
    fn new(row: &'a StoredRow, data: Option<&'a str>) -> Option<Self> {
        Some(Self {
            id: row.row_id?,
            operation_type: row.row_operation_type.as_deref()?,
            user_id: row.row_user_id,
            user_agent: row.row_user_agent.as_deref()?,
            ip_address: row.row_ip_address.as_deref(),
            audit_date: timestamp(row.row_audit_date?),
            created_at: timestamp(row.row_created_at?),
            data: data?,
        })
    }
}

struct ExportedLink {
    linked: LinkedRow,
    row_data: Option<String>,
}

impl FromQueryResult for ExportedLink {
    fn from_query_result(result: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            linked: LinkedRow::from_query_result(result, prefix)?,
            row_data: result.try_get(prefix, "row_data")?,
        })
    }
}

struct UnchainedRow {
    row: StoredRow,
    row_data: Option<String>,
}

impl FromQueryResult for UnchainedRow {
    fn from_query_result(result: &QueryResult, prefix: &str) -> Result<Self, DbErr> {
        Ok(Self {
            row: StoredRow::from_query_result(result, prefix)?,
            row_data: result.try_get(prefix, "row_data")?,
        })
    }
}

/// Lines waiting to be sent, and how many were written in total.
#[derive(Default)]
struct Lines {
    buffer: Vec<u8>,
    written: u64,
}

impl Lines {
    fn push(&mut self, line: &Line<'_>) -> Result<(), ChainError> {
        serde_json::to_writer(&mut self.buffer, line).map_err(|source| ChainError::ExportLine {
            line: self.written + 1,
            source,
        })?;
        self.buffer.push(b'\n');
        self.written += 1;
        Ok(())
    }

    fn take(&mut self) -> Bytes {
        Bytes::from(std::mem::take(&mut self.buffer))
    }
}

/// Keep the first rows of `inner` whose payloads fit the batch, and always one.
fn within_batch_bytes(inner: &str, order: &str) -> String {
    format!(
        "SELECT * FROM (SELECT x.*, \
         sum(coalesce(octet_length(x.row_data), 0)) OVER (ORDER BY x.{order}) AS batch_bytes, \
         row_number() OVER (ORDER BY x.{order}) AS batch_row FROM ({inner}) x) sized \
         WHERE batch_bytes <= {EXPORT_BATCH_BYTES} OR batch_row = 1 ORDER BY sized.{order}"
    )
}

impl ChainService {
    /// Start an export. Everything that can be refused is refused here, before
    /// the first byte; a failure later ends the stream without a trailer.
    pub async fn export(
        self: Arc<Self>,
    ) -> Result<impl Stream<Item = Result<Bytes, ChainError>> + Send + 'static, ChainError> {
        let permit = self
            .exports
            .clone()
            .try_acquire_owned()
            .map_err(|_| ChainError::Busy {
                activity: "exports",
                limit: super::MAX_CONCURRENT_EXPORTS,
            })?;
        // Include the newest rows. If they cannot be linked now, the export is
        // still worth having and its trailer says how many are left out.
        if let Err(error) = self.seal_pending().await {
            tracing::warn!(error = %error, "exporting the audit log without its newest rows");
        }
        let state = self.chain_state().await?.ok_or(ChainError::StateMissing)?;

        Ok(async_stream::try_stream! {
            let _permit = permit;
            let mut lines = Lines::default();
            lines.push(&Line::Header {
                format: EXPORT_FORMAT,
                version: EXPORT_VERSION,
                exported_at: timestamp(Utc::now()),
                chain_started_at: timestamp(state.started_at),
                predates_max_id: state.predates_max_id,
            })?;

            let mut id = 0;
            while let Some(last) = self
                .write_unchained_rows(id, state.predates_max_id, &mut lines)
                .await?
            {
                id = last;
                yield lines.take();
            }

            let mut position = Position::default();
            let mut head = (0, hex::encode(super::GENESIS));
            while let Some(last) = self.write_links(&mut position, &mut lines).await? {
                head = last;
                yield lines.take();
            }

            let pending = self.pending_rows().await?;
            let written = lines.written;
            lines.push(&Line::Trailer {
                lines: written,
                head_seq: head.0,
                head_hash: head.1,
                pending: pending.count,
            })?;
            yield lines.take();
        })
    }

    /// Write the rows after `id` that no link covers. Returns the last id written,
    /// or `None` at the end.
    async fn write_unchained_rows(
        &self,
        id: i32,
        predates_max_id: i32,
        lines: &mut Lines,
    ) -> Result<Option<i32>, ChainError> {
        let inner = format!(
            "SELECT {}, l.data AS row_data \
             FROM (SELECT a.id FROM audit_logs a WHERE a.id > $1 \
                   AND NOT EXISTS (SELECT 1 FROM audit_chain_links c WHERE c.audit_log_id = a.id) \
                   AND NOT EXISTS (SELECT 1 FROM audit_chain_pending p WHERE p.audit_log_id = a.id) \
                   ORDER BY a.id LIMIT $2) page \
             JOIN audit_logs l ON l.id = page.id \
             LEFT JOIN ip_geolocations ip ON ip.id = l.ip_address_id",
            super::STORED_ROW_COLUMNS
        );
        let rows = UnchainedRow::find_by_statement(statement(
            &within_batch_bytes(&inner, "row_id"),
            [id.into(), EXPORT_BATCH_ROWS.into()],
        ))
        .all(self.db.as_ref())
        .await
        .map_err(ChainError::database("read rows without a link to export"))?;
        for exported in &rows {
            if let Some(row) = Row::new(&exported.row, exported.row_data.as_deref()) {
                lines.push(&Line::UnchainedRow {
                    predates_chain: row.id <= predates_max_id,
                    row,
                })?;
            }
        }
        Ok(rows.last().and_then(|exported| exported.row.row_id))
    }

    /// Write the links after `position` with their rows. Returns the last entry
    /// covered and its hash, or `None` at the end.
    async fn write_links(
        &self,
        position: &mut Position,
        lines: &mut Lines,
    ) -> Result<Option<(i64, String)>, ChainError> {
        let inner = linked_rows_sql(", l.data AS row_data", LINKS_AFTER_SQL);
        let links = ExportedLink::find_by_statement(statement(
            &within_batch_bytes(&inner, "seq"),
            position.values(EXPORT_BATCH_ROWS),
        ))
        .all(self.db.as_ref())
        .await
        .map_err(ChainError::database("read links to export"))?;
        let now = Utc::now();
        for exported in &links {
            let link = &exported.linked.link;
            let line = if link.kind == KIND_EXPIRED {
                Line::Expired {
                    version: link.version,
                    seq: link.seq,
                    last_seq: link.last_seq,
                    prev_hash: hex::encode(&link.prev_hash),
                    hash: hex::encode(&link.hash),
                    seal: hex::encode(&link.seal),
                    operation_type: &link.operation_type,
                    audit_date: timestamp(link.audit_date),
                    sealed_at: timestamp(link.sealed_at),
                }
            } else {
                Line::Entry {
                    version: link.version,
                    seq: link.seq,
                    prev_hash: hex::encode(&link.prev_hash),
                    hash: hex::encode(&link.hash),
                    seal: hex::encode(&link.seal),
                    content_hash: link.content_hash.as_ref().map(hex::encode),
                    audit_log_id: link.audit_log_id,
                    user_id: link.user_id,
                    operation_type: &link.operation_type,
                    audit_date: timestamp(link.audit_date),
                    sealed_at: timestamp(link.sealed_at),
                    row_state: match exported.linked.row_state(now) {
                        RowState::Unchanged => "unchanged",
                        RowState::Altered => "altered",
                        RowState::Expired => "expired",
                        RowState::Missing => "missing",
                    },
                    row: Row::new(exported.linked.row(), exported.row_data.as_deref()),
                }
            };
            lines.push(&line)?;
            position.advance(link);
        }
        Ok(links.last().map(|exported| {
            let link = &exported.linked.link;
            (link.last_seq, hex::encode(&link.hash))
        }))
    }
}
