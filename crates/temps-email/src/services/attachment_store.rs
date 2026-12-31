// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the database keeps of the files attached to an email.
//!
//! Their names, types and sizes stay on the email. Their content is kept only
//! for an email that was captured instead of delivered, because that is the
//! only one that can be resent, and only for [`KEPT_DAYS`] days. A delivered
//! email never has its files written at all.

use bytes::Bytes;
use sea_orm::{
    sea_query::OnConflict, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseBackend,
    DatabaseConnection, DatabaseTransaction, DbErr, EntityTrait, QueryFilter, QueryOrder,
    Statement,
};
use serde::{Deserialize, Serialize};
use temps_core::DBDateTime;
use temps_entities::{email_attachment_contents, emails};
use uuid::Uuid;

use crate::attachments::EmailAttachment;
use crate::errors::EmailError;

/// How long the files of a captured email are kept for a resend.
pub const KEPT_DAYS: i64 = 7;
/// Most bytes kept for all captured emails together. Past it the files of a
/// newly captured email are not kept, so an application that sends while
/// delivery is broken cannot fill the disk within the retention.
const MAX_KEPT_BYTES: i64 = 1024 * 1024 * 1024;
/// Advisory lock around counting what is kept and adding to it, so two emails
/// captured at once cannot both take the last of the space.
const KEPT_BYTES_LOCK: i64 = 0x7465_6d70_6b65_7074; // "tempkept"

/// One entry of `emails.attachments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAttachment {
    pub filename: String,
    pub content_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_id: Option<String>,
    pub size_bytes: u64,
    pub sha256: String,
}

impl From<&EmailAttachment> for StoredAttachment {
    fn from(file: &EmailAttachment) -> Self {
        Self {
            filename: file.filename().to_string(),
            content_type: file.content_type().to_string(),
            content_id: file.content_id().map(str::to_string),
            size_bytes: file.content().len() as u64,
            sha256: file.sha256().to_string(),
        }
    }
}

/// The value of `emails.attachments`: `None` for an email without files.
pub fn describe(
    attachments: &[EmailAttachment],
) -> Result<Option<serde_json::Value>, serde_json::Error> {
    if attachments.is_empty() {
        return Ok(None);
    }
    let stored: Vec<StoredAttachment> = attachments.iter().map(Into::into).collect();
    serde_json::to_value(stored).map(Some)
}

/// The files an email was sent with, as its history describes them.
pub fn described(email: &emails::Model) -> Result<Vec<StoredAttachment>, serde_json::Error> {
    match &email.attachments {
        Some(value) => serde_json::from_value(value.clone()),
        None => Ok(Vec::new()),
    }
}

/// Whether the files of an email recorded at `recorded_at` are past their
/// retention. It counts from the email's first send, not from its latest
/// attempt, so resending an email never extends it.
pub fn expired(recorded_at: DBDateTime, now: DBDateTime) -> bool {
    recorded_at < now - chrono::Duration::days(KEPT_DAYS)
}

/// Keep the content of a captured email's files. `Ok(false)` when too much
/// is kept already and nothing was written. Content that is already kept
/// stays as it is, and content written again, because the sweep took it
/// during a resend, is as old as the email (`recorded_at`).
///
/// Other emails wait to be counted until `transaction` ends, so commit it
/// right after.
pub async fn keep(
    transaction: &DatabaseTransaction,
    email_id: Uuid,
    recorded_at: DBDateTime,
    attachments: &[EmailAttachment],
) -> Result<bool, DbErr> {
    keep_within(
        MAX_KEPT_BYTES,
        transaction,
        email_id,
        recorded_at,
        attachments,
    )
    .await
}

async fn keep_within(
    max_kept_bytes: i64,
    transaction: &DatabaseTransaction,
    email_id: Uuid,
    recorded_at: DBDateTime,
    attachments: &[EmailAttachment],
) -> Result<bool, DbErr> {
    transaction
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT pg_advisory_xact_lock($1)",
            [KEPT_BYTES_LOCK.into()],
        ))
        .await?;
    // `octet_length` of an uncompressed, out-of-line value reads its size
    // from the pointer in the row, not the content.
    let kept: i64 = transaction
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT COALESCE(SUM(octet_length(content)), 0)::bigint AS kept \
             FROM email_attachment_contents WHERE email_id <> $1",
            [email_id.into()],
        ))
        .await?
        .map(|row| row.try_get("", "kept"))
        .transpose()?
        .unwrap_or(0);
    let adding: i64 = attachments.iter().map(|f| f.content().len() as i64).sum();
    if kept.saturating_add(adding) > max_kept_bytes {
        return Ok(false);
    }
    let rows = attachments.iter().enumerate().map(|(position, file)| {
        email_attachment_contents::ActiveModel {
            email_id: Set(email_id),
            position: Set(position as i32),
            content: Set(file.content().to_vec()),
            created_at: Set(recorded_at),
        }
    });
    // One statement, so either every file is kept or none is.
    email_attachment_contents::Entity::insert_many(rows)
        .on_conflict(
            OnConflict::columns([
                email_attachment_contents::Column::EmailId,
                email_attachment_contents::Column::Position,
            ])
            .do_nothing()
            .to_owned(),
        )
        .exec_without_returning(transaction)
        .await?;
    Ok(true)
}

/// The files of an email about to be resent.
pub async fn load(
    db: &DatabaseConnection,
    email: &emails::Model,
) -> Result<Vec<EmailAttachment>, EmailError> {
    let described = described(email)?;
    if described.is_empty() {
        return Ok(Vec::new());
    }
    let contents = email_attachment_contents::Entity::find()
        .filter(email_attachment_contents::Column::EmailId.eq(email.id))
        .order_by_asc(email_attachment_contents::Column::Position)
        .all(db)
        .await?;
    let gone = || EmailError::NotResendable {
        email_id: email.id,
        status: email.status.clone(),
        reason: format!(
            "its attached files are gone. Temps keeps the files of a captured email for up to \
             {KEPT_DAYS} days; send the email again from your application instead"
        ),
    };
    if contents.len() != described.len() {
        return Err(gone());
    }
    described
        .into_iter()
        .zip(contents)
        .enumerate()
        .map(|(index, (file, row))| {
            let loaded = EmailAttachment::new(
                index + 1,
                &file.filename,
                &file.content_type,
                file.content_id.as_deref(),
                Bytes::from(row.content),
            )?;
            if row.position == index as i32 && loaded.sha256() == file.sha256 {
                Ok(loaded)
            } else {
                Err(gone())
            }
        })
        .collect()
}

/// Delete the content of an email that will not be sent again.
pub async fn discard(db: &impl ConnectionTrait, email_id: Uuid) -> Result<(), DbErr> {
    email_attachment_contents::Entity::delete_many()
        .filter(email_attachment_contents::Column::EmailId.eq(email_id))
        .exec(db)
        .await?;
    Ok(())
}

/// Delete content past its retention, and content left behind by an email
/// that has since been delivered. Returns the number of files deleted.
pub async fn sweep(db: &DatabaseConnection) -> Result<u64, DbErr> {
    let result = db
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "DELETE FROM email_attachment_contents c USING emails e \
             WHERE e.id = c.email_id \
               AND (c.created_at < now() - make_interval(days => $1) \
                 OR e.status IN ('sent', 'delivery_unknown'))",
            [(KEPT_DAYS as i32).into()],
        ))
        .await?;
    Ok(result.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ActiveModelTrait, MockDatabase, MockExecResult, TransactionTrait, Value};
    use std::collections::BTreeMap;

    /// A database that keeps `kept` bytes already.
    fn keeping(kept: i64) -> DatabaseConnection {
        MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([[BTreeMap::from([("kept", Value::from(kept))])]])
            // The lock, then the files.
            .append_exec_results([1, 1].map(|rows_affected| MockExecResult {
                last_insert_id: 0,
                rows_affected,
            }))
            .into_connection()
    }

    #[tokio::test]
    async fn files_are_kept_up_to_the_total_and_not_past_it() {
        let file = EmailAttachment::new(1, "a.txt", "text/plain", None, Bytes::from_static(b"abc"))
            .unwrap();
        for (kept, fits) in [(MAX_KEPT_BYTES - 3, true), (MAX_KEPT_BYTES - 2, false)] {
            let db = keeping(kept);
            let transaction = db.begin().await.unwrap();
            let result = keep(
                &transaction,
                Uuid::new_v4(),
                chrono::Utc::now(),
                std::slice::from_ref(&file),
            )
            .await;
            assert_eq!(result.unwrap(), fits);
            transaction.commit().await.unwrap();
            let statements: Vec<String> = db
                .into_transaction_log()
                .iter()
                .flat_map(|entry| entry.statements().to_vec())
                .map(|statement| statement.sql)
                .collect();
            let position = |start: &str| statements.iter().position(|sql| sql.starts_with(start));
            assert!(
                position("SELECT pg_advisory_xact_lock") < position("SELECT COALESCE"),
                "counted before the lock was taken: {statements:?}"
            );
            assert_eq!(
                position("INSERT").is_some(),
                fits,
                "nothing is written past the total"
            );
        }
    }

    /// The last of the space, wanted by two emails at once.
    #[tokio::test]
    async fn two_emails_captured_at_once_do_not_share_the_last_of_the_space() {
        let db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Skipping Docker-dependent email test: {error}");
                return;
            }
            Err(error) => panic!("Email test database or migrations failed: {error}"),
        };
        let ids = [Uuid::new_v4(), Uuid::new_v4()];
        for id in ids {
            emails::ActiveModel {
                id: Set(id),
                from_address: Set("app@example.com".to_string()),
                to_addresses: Set(serde_json::json!(["a@example.com"])),
                subject: Set("Hi".to_string()),
                status: Set("captured".to_string()),
                track_opens: Set(false),
                track_clicks: Set(false),
                open_count: Set(0),
                click_count: Set(0),
                ..Default::default()
            }
            .insert(db.db.as_ref())
            .await
            .expect("email");
        }
        let file = EmailAttachment::new(1, "a.txt", "text/plain", None, Bytes::from_static(b"abc"))
            .unwrap();

        let first = db.db.begin().await.unwrap();
        let now = chrono::Utc::now();
        assert!(
            keep_within(5, &first, ids[0], now, std::slice::from_ref(&file))
                .await
                .unwrap()
        );
        let mut second = tokio::spawn({
            let db = db.db.clone();
            async move {
                let second = db.begin().await?;
                let kept = keep_within(5, &second, ids[1], now, &[file]).await?;
                second.commit().await?;
                Ok::<_, DbErr>(kept)
            }
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), &mut second)
                .await
                .is_err(),
            "the second did not wait for the first to be counted"
        );
        first.commit().await.unwrap();
        assert!(!second.await.unwrap().unwrap(), "3 + 3 bytes fit in 5");
    }
}
