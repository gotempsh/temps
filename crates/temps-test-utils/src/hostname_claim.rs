// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Driving a hostname claim into the window between its checks and its
//! hostname lock.

use std::future::Future;
use std::time::Duration;

use sea_orm::{
    ConnectionTrait, DatabaseBackend, DatabaseConnection, DbErr, Statement, TransactionTrait,
};

/// The lock `temps_entities::status_page_domains::lock_hostname_claim` takes for
/// a name directly under `$1`.
const LOCK: &str = "SELECT pg_advisory_xact_lock(hashtext('hostname-claim:' || $1))";

/// Sessions waiting for that lock.
const WAITING: &str = "SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted \
     AND objid = (hashtext('hostname-claim:' || $1)::bigint & 4294967295)::oid";

/// Run `claim` of `host` while a settings change makes `host` the console's: the
/// claim starts with the name still free, is held at the hostname lock, and
/// goes on once the change has committed. Fails if the claim never waits.
///
/// Give each test its own parent domain: the lock is shared by the whole
/// database, whatever schema a test uses.
pub async fn claim_while_console_moves_to<F: Future>(
    db: &DatabaseConnection,
    host: &str,
    claim: F,
) -> Result<F::Output, DbErr> {
    let parent = host.split_once('.').map_or(host, |(_, parent)| parent);
    let on_parent =
        |sql: &str| Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, [parent.into()]);

    let change = db.begin().await?;
    change.execute(on_parent(LOCK)).await?;
    change
        .execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO settings (id, data, created_at, updated_at) \
             VALUES (1, json_build_object('external_url', $1::text), now(), now()) \
             ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data",
            [format!("https://{host}").into()],
        ))
        .await?;

    let waiting = async {
        loop {
            if db.query_one(on_parent(WAITING)).await?.is_some() {
                return Ok::<_, DbErr>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    tokio::pin!(claim);
    tokio::select! {
        _ = &mut claim => {
            return Err(DbErr::Custom(format!(
                "the claim of {host} finished without taking its hostname lock"
            )));
        }
        waited = tokio::time::timeout(Duration::from_secs(30), waiting) => {
            waited.map_err(|_| {
                DbErr::Custom(format!("the claim of {host} never reached its hostname lock"))
            })??;
        }
    }
    change.commit().await?;
    Ok(claim.await)
}
