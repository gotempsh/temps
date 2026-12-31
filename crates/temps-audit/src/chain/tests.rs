// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The chain against a real database: what is linked, what tampering looks
//! like, and what must not look like tampering.

use super::verify::PageLimits;
use super::*;
use crate::services::audit_service::{
    AuditService, PERMISSION_DENIED_PRUNE_BATCH_SIZE, PERMISSION_DENIED_RETENTION_DAYS,
};
use futures::TryStreamExt;
use sea_orm::TransactionTrait;
use temps_core::{AuditOperation, AuditResult};
use temps_geo::{GeoIpService, IpAddressService, MockGeoIpService};
use temps_test_utils::TestDatabase;

struct Fixture {
    test: TestDatabase,
    chain: Arc<ChainService>,
}

impl Fixture {
    /// A migrated database, or `None` when none can be reached.
    async fn new() -> Option<Self> {
        if !temps_test_utils::external_database_configured()
            && !temps_test_utils::docker_available().await
        {
            eprintln!("Skipping audit chain test: database unavailable");
            return None;
        }
        let test = TestDatabase::with_migrations().await.unwrap();
        let chain = Arc::new(ChainService::new(test.connection_arc(), encryption("one")));
        Some(Self { test, chain })
    }

    /// A fixture whose chain holds `count` plain rows.
    async fn with_rows(count: i64) -> Option<Self> {
        let fixture = Self::new().await?;
        fixture.write(count).await;
        assert_eq!(fixture.chain.seal_pending().await.unwrap(), count as u64);
        Some(fixture)
    }

    fn db(&self) -> Arc<DbConnection> {
        self.test.connection_arc()
    }

    async fn sql(&self, sql: &str) -> u64 {
        self.db()
            .execute_unprepared(sql)
            .await
            .unwrap()
            .rows_affected()
    }

    async fn number(&self, sql: &str) -> i64 {
        self.db()
            .query_one(statement(sql, []))
            .await
            .unwrap()
            .unwrap()
            .try_get_by_index(0)
            .unwrap()
    }

    async fn write(&self, count: i64) {
        self.sql(&format!(
            "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
             SELECT 'fixture','FIXTURE','{{\"n\":' || n || '}}',now(),now() \
             FROM generate_series(1,{count}) n"
        ))
        .await;
    }

    /// Permission denials `days` old, as the recorder would have left them.
    async fn write_denials(&self, count: i64, days: i64) {
        self.sql(&format!(
            "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
             SELECT 'fixture','PERMISSION_DENIED','{{}}',now()-interval '{days} days',\
             now()-interval '{days} days' FROM generate_series(1,{count})"
        ))
        .await;
    }

    async fn page(&self, cursor: Option<&str>) -> VerificationPage {
        self.chain.verify(cursor).await.unwrap()
    }

    /// Verify everything, following cursors in pages small enough to need them.
    async fn verify(&self) -> VerificationPage {
        let limits = PageLimits {
            items: 1,
            time: Duration::from_secs(60),
        };
        let mut cursor: Option<String> = None;
        let mut whole: Option<VerificationPage> = None;
        for _ in 0..1_000 {
            let page = self
                .chain
                .verify_within(cursor.as_deref(), limits)
                .await
                .unwrap();
            cursor = page.next_cursor.clone();
            whole = Some(match whole {
                None => page,
                Some(before) => VerificationPage {
                    status: if before.status == ChainStatus::Broken {
                        before.status
                    } else {
                        page.status
                    },
                    entries_checked: before.entries_checked + page.entries_checked,
                    entries_expired: before.entries_expired + page.entries_expired,
                    problem_count: before.problem_count + page.problem_count,
                    first_problem: before.first_problem.or(page.first_problem),
                    rows_before_chain: before.rows_before_chain + page.rows_before_chain,
                    head: page.head.or(before.head),
                    ..page
                },
            });
            if cursor.is_none() {
                // One unbounded page has to agree with many small ones.
                let single = self.page(None).await;
                let whole = whole.unwrap();
                assert_eq!(single.status, whole.status);
                assert_eq!(single.problem_count, whole.problem_count);
                assert_eq!(single.first_problem, whole.first_problem);
                assert_eq!(single.entries_checked, whole.entries_checked);
                return whole;
            }
        }
        panic!("verification did not finish");
    }

    async fn assert_intact(&self, entries: u64) -> VerificationPage {
        let result = self.verify().await;
        assert_eq!(result.first_problem, None);
        assert_eq!(result.status, ChainStatus::Intact);
        assert_eq!(result.entries_checked, entries);
        result
    }

    async fn assert_problem(&self, kind: ChainProblemKind, seq: Option<i64>) -> VerificationPage {
        let result = self.verify().await;
        assert_eq!(result.status, ChainStatus::Broken, "{result:?}");
        let problem = result.first_problem.clone().unwrap();
        assert_eq!((problem.kind, problem.seq), (kind, seq), "{problem:?}");
        result
    }

    async fn export(&self) -> Vec<serde_json::Value> {
        let bytes: Vec<Bytes> = self
            .chain
            .clone()
            .export()
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        String::from_utf8(bytes.concat())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn audit_service(&self) -> AuditService {
        let geoip = Arc::new(GeoIpService::Mock(MockGeoIpService::new()));
        AuditService::new(self.db(), Arc::new(IpAddressService::new(self.db(), geoip)))
            .with_chain_signal(self.chain.written_signal())
    }

    async fn done(mut self) {
        drop(self.chain);
        self.test.cleanup().await;
    }
}

use bytes::Bytes;

fn encryption(password: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new_from_password(password))
}

struct Operation {
    user_id: Option<i32>,
    ip_address: Option<&'static str>,
}

impl AuditOperation for Operation {
    fn operation_type(&self) -> String {
        "FIXTURE".to_string()
    }
    fn user_id(&self) -> Option<i32> {
        self.user_id
    }
    fn ip_address(&self) -> Option<String> {
        self.ip_address.map(str::to_string)
    }
    fn user_agent(&self) -> &str {
        "fixture"
    }
    fn serialize(&self) -> AuditResult<String> {
        Ok(r#"{"resource_id":"fixture"}"#.to_string())
    }
}

#[tokio::test]
async fn an_empty_chain_has_not_started_and_new_rows_extend_it() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let result = fixture.verify().await;
    assert_eq!(result.status, ChainStatus::NotStarted);
    // A pass without rows creates the key, once.
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 0);
    let key = "SELECT count(*) FROM audit_chain_state WHERE signing_key_encrypted IS NOT NULL";
    assert_eq!(fixture.number(key).await, 1);
    assert_eq!(fixture.verify().await.status, ChainStatus::NotStarted);

    fixture.write(3).await;
    let waiting = fixture.verify().await;
    assert_eq!(waiting.pending.count, 3);
    assert!(waiting.pending.oldest.is_some());
    assert_eq!(waiting.problem_count, 0, "a queued row is not a problem");

    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 3);
    fixture.write(2).await;
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 2);
    let result = fixture.assert_intact(5).await;
    assert_eq!(result.pending.count, 0);
    assert_eq!(result.head.unwrap().seq, 5);
    fixture.done().await;
}

/// The key never reaches the database in the clear.
#[tokio::test]
async fn the_signing_key_is_stored_encrypted() {
    let Some(fixture) = Fixture::with_rows(1).await else {
        return;
    };
    let state = verify::chain_state(&fixture.chain.begin_read().await.unwrap())
        .await
        .unwrap()
        .unwrap();
    let stored = state.signing_key_encrypted.clone().unwrap();
    let key = encryption("one").decrypt_string(&stored).unwrap();
    assert_eq!(key.len(), 64);
    assert!(!stored.contains(&key));
    assert!(!format!("{state:?}").contains(&stored));
    fixture.done().await;
}

/// Many writers, two sealers in different "processes": one chain, no fork, no
/// gap, no row left behind.
#[tokio::test]
async fn concurrent_writers_and_sealers_build_one_chain() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    const WRITERS: usize = 16;
    const ROWS: usize = 25;
    let other = Arc::new(ChainService::new(fixture.db(), encryption("one")));
    let audit = Arc::new(fixture.audit_service());
    let sealers: Vec<_> = [fixture.chain.clone(), other]
        .into_iter()
        .map(|chain| {
            tokio::spawn(async move {
                loop {
                    chain.seal_pending().await.unwrap();
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let writers: Vec<_> = (0..WRITERS)
        .map(|_| {
            let audit = audit.clone();
            tokio::spawn(async move {
                for _ in 0..ROWS {
                    audit
                        .create_audit_log_typed(&Operation {
                            user_id: None,
                            ip_address: Some("203.0.113.5"),
                        })
                        .await
                        .unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.await.unwrap();
    }
    for sealer in &sealers {
        assert!(!sealer.is_finished(), "a sealer failed");
        sealer.abort();
    }
    for sealer in sealers {
        let _ = sealer.await;
    }
    fixture.chain.seal_pending().await.unwrap();
    let rows = (WRITERS * ROWS) as u64;
    fixture.assert_intact(rows).await;
    assert_eq!(
        fixture
            .number("SELECT count(DISTINCT prev_hash) FROM audit_chain_links")
            .await as u64,
        rows,
        "two entries follow the same one"
    );
    drop(audit);
    fixture.done().await;
}

/// A row written inside a long transaction does not hold up other writers or
/// the sealer, and is linked once it commits, after rows with higher ids.
#[tokio::test]
async fn a_row_committed_late_is_linked_late() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let db = fixture.db();
    let open = db.begin().await.unwrap();
    open.execute_unprepared(
        "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
         VALUES('fixture','LATE','{}',now(),now())",
    )
    .await
    .unwrap();
    fixture.write(2).await;
    let sealed = tokio::time::timeout(Duration::from_secs(5), fixture.chain.seal_pending())
        .await
        .expect("the sealer waited for an open transaction");
    assert_eq!(sealed.unwrap(), 2);
    fixture.assert_intact(2).await;
    open.commit().await.unwrap();
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 1);
    fixture.assert_intact(3).await;
    drop(db);
    fixture.done().await;
}

/// The writer's signal links a row at once, not after the sealer's interval,
/// and an audited operation does not depend on the chain.
#[tokio::test]
async fn a_written_row_is_linked_at_once_and_a_broken_chain_does_not_fail_the_write() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let audit = fixture.audit_service();
    let operation = Operation {
        user_id: None,
        ip_address: None,
    };
    let sealer = tokio::spawn(fixture.chain.clone().run_sealer());
    tokio::time::sleep(Duration::from_millis(300)).await;
    audit.create_audit_log_typed(&operation).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while fixture
            .number("SELECT count(*) FROM audit_chain_links")
            .await
            == 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the row was not linked at once");
    sealer.abort();
    let _ = sealer.await;

    fixture
        .sql("UPDATE audit_chain_state SET signing_key_encrypted = 'not a key'")
        .await;
    audit.create_audit_log_typed(&operation).await.unwrap();
    assert!(matches!(
        fixture.chain.seal_pending().await,
        Err(ChainError::KeyUnusable { .. })
    ));
    assert_eq!(fixture.number("SELECT count(*) FROM audit_logs").await, 2);
    fixture
        .assert_problem(ChainProblemKind::KeyUnusable, None)
        .await;
    drop(audit);
    fixture.done().await;
}

#[tokio::test]
async fn an_edited_row_is_reported_whichever_column_changed() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql("INSERT INTO users(id,name,email) VALUES(901,'A','a@example.com'),(902,'B','b@example.com')")
        .await;
    let audit = fixture.audit_service();
    for user_id in [901, 902, 901] {
        audit
            .create_audit_log_typed(&Operation {
                user_id: Some(user_id),
                ip_address: Some("203.0.113.5"),
            })
            .await
            .unwrap();
    }
    fixture.chain.seal_pending().await.unwrap();
    fixture.assert_intact(3).await;
    let second = fixture
        .number("SELECT audit_log_id::bigint FROM audit_chain_links WHERE seq = 2")
        .await;
    for (column, value) in [
        ("data", "'{}'"),
        ("operation_type", "'OTHER'"),
        ("user_agent", "'other'"),
        ("audit_date", "audit_date + interval '1 microsecond'"),
        ("created_at", "created_at - interval '1 day'"),
        ("ip_address_id", "NULL"),
        ("user_id", "901"),
        // Clearing the actor is only explained by a deleted account.
        ("user_id", "NULL"),
    ] {
        fixture
            .sql(&format!(
                "CREATE TABLE kept AS SELECT * FROM audit_logs WHERE id = {second}"
            ))
            .await;
        fixture
            .sql(&format!(
                "UPDATE audit_logs SET {column} = {value} WHERE id = {second}"
            ))
            .await;
        let result = fixture
            .assert_problem(ChainProblemKind::RowAltered, Some(2))
            .await;
        assert_eq!(result.problem_count, 1, "{column}");
        assert_eq!(
            result.first_problem.unwrap().audit_log_id,
            Some(second as i32)
        );
        fixture
            .sql(&format!(
                "UPDATE audit_logs l SET {column} = kept.{column} FROM kept WHERE l.id = kept.id"
            ))
            .await;
        fixture.sql("DROP TABLE kept").await;
        fixture.assert_intact(3).await;
    }
    // The address is a reference; changing what it points at changes the row.
    fixture
        .sql("UPDATE ip_geolocations SET ip_address = '203.0.113.6'")
        .await;
    fixture
        .assert_problem(ChainProblemKind::RowAltered, Some(1))
        .await;
    drop(audit);
    fixture.done().await;
}

#[tokio::test]
async fn a_row_deleted_in_the_middle_or_at_the_end_is_reported() {
    let Some(fixture) = Fixture::with_rows(5).await else {
        return;
    };
    let delete = |seq: i64| {
        format!(
            "DELETE FROM audit_logs WHERE id = \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq = {seq})"
        )
    };
    fixture.sql(&delete(5)).await;
    let result = fixture
        .assert_problem(ChainProblemKind::RowMissing, Some(5))
        .await;
    assert_eq!(result.problem_count, 1);
    fixture.sql(&delete(3)).await;
    let result = fixture
        .assert_problem(ChainProblemKind::RowMissing, Some(3))
        .await;
    assert_eq!(result.problem_count, 2, "both are counted");
    assert_eq!(
        result.first_problem.unwrap().operation_type.unwrap(),
        "FIXTURE"
    );
    fixture.done().await;
}

/// Removing the links with the rows does not hide it either.
#[tokio::test]
async fn links_removed_from_the_middle_or_the_end_are_reported() {
    let Some(fixture) = Fixture::with_rows(6).await else {
        return;
    };
    let delete = |seqs: &str| {
        format!(
            "DELETE FROM audit_logs WHERE id IN \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq IN ({seqs})); \
             DELETE FROM audit_chain_links WHERE seq IN ({seqs})"
        )
    };
    fixture.sql(&delete("5,6")).await;
    fixture
        .assert_problem(ChainProblemKind::EntryMissing, Some(5))
        .await;

    // New rows are still linked after the genuine head, and the gap stays.
    fixture.write(1).await;
    fixture.chain.seal_pending().await.unwrap();
    let result = fixture
        .assert_problem(ChainProblemKind::EntryMissing, Some(5))
        .await;
    assert_eq!(result.head.unwrap().seq, 7);

    fixture.sql(&delete("2,3")).await;
    let result = fixture
        .assert_problem(ChainProblemKind::EntryMissing, Some(2))
        .await;
    assert_eq!(result.problem_count, 2);
    assert_eq!(
        result.first_problem.unwrap().detail,
        "Chain entries 2 to 3 were removed."
    );
    fixture.done().await;
}

/// Cutting the end off and moving the head back needs a seal only this
/// instance can make, and the next pass does not repair the evidence away.
#[tokio::test]
async fn a_head_moved_back_to_hide_a_truncation_is_reported_for_good() {
    let Some(fixture) = Fixture::with_rows(4).await else {
        return;
    };
    fixture
        .sql(
            "DELETE FROM audit_logs WHERE id IN \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq > 2); \
             DELETE FROM audit_chain_links WHERE seq > 2; \
             UPDATE audit_chain_state SET head_seq = 2, head_hash = \
             (SELECT hash FROM audit_chain_links WHERE seq = 2), head_seal = \
             (SELECT seal FROM audit_chain_links WHERE seq = 2)",
        )
        .await;
    fixture
        .assert_problem(ChainProblemKind::HeadAltered, None)
        .await;
    fixture.write(2).await;
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 2);
    let result = fixture
        .assert_problem(ChainProblemKind::EntryMissing, Some(3))
        .await;
    assert_eq!(result.problem_count, 1, "the new entries are sound");
    fixture.done().await;
}

/// Rewriting a row and recomputing the public hashes still needs the key.
#[tokio::test]
async fn a_recomputed_link_fails_its_seal() {
    let Some(fixture) = Fixture::with_rows(3).await else {
        return;
    };
    let mut link = audit_chain_links::Entity::find_by_id(2)
        .one(fixture.db().as_ref())
        .await
        .unwrap()
        .unwrap();
    let forged = EntryContent {
        seq: 2,
        prev_hash: &link.prev_hash,
        audit_log_id: link.audit_log_id.unwrap(),
        user_id: None,
        operation_type: "FORGED",
        audit_date: link.audit_date,
        content_hash: link.content_hash.as_deref().unwrap(),
        sealed_at: link.sealed_at,
    }
    .hash();
    link.hash = forged.to_vec();
    fixture
        .db()
        .execute(statement(
            "UPDATE audit_chain_links SET operation_type = 'FORGED', hash = $1 WHERE seq = 2",
            [link.hash.into()],
        ))
        .await
        .unwrap();
    let result = fixture
        .assert_problem(ChainProblemKind::EntryAltered, Some(2))
        .await;
    assert_eq!(result.problem_count, 1);
    fixture.done().await;
}

/// A link that claims to cover the rest of the chain does not end the walk.
#[tokio::test]
async fn a_forged_run_cannot_swallow_the_entries_after_it() {
    let Some(fixture) = Fixture::with_rows(4).await else {
        return;
    };
    fixture
        .sql(
            "UPDATE audit_chain_links SET kind = 'expired', audit_log_id = NULL, \
             content_hash = NULL, last_seq = 9223372036854775807 WHERE seq = 2; \
             UPDATE audit_logs SET data = 'edited' WHERE id = \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq = 3)",
        )
        .await;
    let page = fixture.page(None).await;
    let first = page.first_problem.unwrap();
    assert_eq!(
        (first.kind, first.seq),
        (ChainProblemKind::EntryAltered, Some(2))
    );
    // The run, the edited row and the row the run no longer names.
    assert_eq!(page.problem_count, 3);
    let export = fixture.export().await;
    let seqs: Vec<_> = export
        .iter()
        .filter_map(|line| line["seq"].as_i64())
        .collect();
    assert_eq!(seqs, [1, 2, 3, 4]);
    fixture.done().await;
}

/// The same on the last link, where nothing after it shows where it ends. The
/// check has to finish and say so, page by page too, and new rows are linked.
#[tokio::test]
async fn an_altered_last_link_does_not_stall_the_check_or_the_sealer() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let mut rows = 3;
    fixture.write(rows).await;
    fixture.chain.seal_pending().await.unwrap();
    for claimed in ["last_seq + 1", "9223372036854775807"] {
        fixture
            .sql(&format!(
                "UPDATE audit_chain_links SET last_seq = {claimed} WHERE seq = {rows}"
            ))
            .await;
        for items in [1, 1_000] {
            let limits = PageLimits {
                items,
                time: Duration::from_secs(60),
            };
            let mut cursor = None;
            let mut first = None;
            for _ in 0..10 {
                let page = fixture
                    .chain
                    .verify_within(cursor.as_deref(), limits)
                    .await
                    .unwrap();
                first = first.or(page.first_problem);
                assert_ne!(page.next_cursor, cursor.or(Some(String::new())));
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
            assert_eq!(cursor, None, "the check did not finish");
            let first = first.unwrap();
            assert_eq!(first.kind, ChainProblemKind::EntryAltered);
        }
        fixture.write(1).await;
        assert_eq!(fixture.chain.seal_pending().await.unwrap(), 1);
        rows += 1;
        let page = fixture.page(None).await;
        assert_eq!(page.head.unwrap().seq, rows);
        assert_eq!(page.pending.count, 0);
    }
    // One altered link for each claim, and nothing else.
    assert_eq!(fixture.page(None).await.problem_count, 2);
    fixture.done().await;
}

/// A row that bypassed the trigger, and one deleted before it was linked.
#[tokio::test]
async fn rows_written_or_removed_behind_the_chain_are_reported() {
    let Some(fixture) = Fixture::with_rows(2).await else {
        return;
    };
    fixture
        .sql("ALTER TABLE audit_logs DISABLE TRIGGER audit_chain_enqueue")
        .await;
    fixture.write(1).await;
    fixture
        .sql("ALTER TABLE audit_logs ENABLE TRIGGER audit_chain_enqueue")
        .await;
    let result = fixture
        .assert_problem(ChainProblemKind::RowUnlinked, None)
        .await;
    assert_eq!(result.problem_count, 1);
    let export = fixture.export().await;
    let unchained: Vec<_> = export
        .iter()
        .filter(|line| line["type"] == "unchained_row")
        .collect();
    assert_eq!(unchained.len(), 1);
    assert_eq!(unchained[0]["predates_chain"], false);

    fixture
        .sql("DELETE FROM audit_logs WHERE id NOT IN (SELECT audit_log_id FROM audit_chain_links)")
        .await;
    fixture.write(1).await;
    fixture
        .sql("DELETE FROM audit_logs WHERE id IN (SELECT audit_log_id FROM audit_chain_pending)")
        .await;
    fixture.chain.seal_pending().await.unwrap();
    fixture
        .assert_problem(ChainProblemKind::RowMissing, Some(3))
        .await;
    fixture.done().await;
}

/// The same id deleted and written again is reported, and never stops the
/// chain.
#[tokio::test]
async fn a_row_replaced_under_its_own_id_is_reported() {
    let Some(fixture) = Fixture::with_rows(2).await else {
        return;
    };
    fixture
        .sql(
            "CREATE TABLE kept AS SELECT * FROM audit_logs ORDER BY id LIMIT 1; \
             DELETE FROM audit_logs WHERE id = (SELECT id FROM kept); \
             UPDATE kept SET data = 'replaced'; \
             INSERT INTO audit_logs SELECT * FROM kept",
        )
        .await;
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 1);
    let result = fixture
        .assert_problem(ChainProblemKind::RowAltered, Some(1))
        .await;
    assert_eq!(result.problem_count, 1);
    fixture.done().await;
}

#[tokio::test]
async fn rows_older_than_the_chain_are_counted_and_not_judged() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    // The state of an instance that upgraded with three rows in its log.
    fixture.write(3).await;
    fixture
        .sql(
            "DELETE FROM audit_chain_pending; UPDATE audit_chain_state \
             SET predates_max_id = (SELECT max(id) FROM audit_logs)",
        )
        .await;
    let result = fixture.verify().await;
    assert_eq!(result.status, ChainStatus::NotStarted);
    assert_eq!(result.rows_before_chain, 3);

    fixture.write(2).await;
    fixture.chain.seal_pending().await.unwrap();
    let result = fixture.assert_intact(2).await;
    assert_eq!(result.rows_before_chain, 3);

    // They are exported as what they are.
    let export = fixture.export().await;
    let kinds: Vec<_> = export
        .iter()
        .map(|line| line["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "header",
            "unchained_row",
            "unchained_row",
            "unchained_row",
            "entry",
            "entry",
            "trailer"
        ]
    );
    assert_eq!(export[1]["predates_chain"], true);

    // Declaring more rows older than the chain, to excuse one without a
    // link, breaks the sealed head.
    fixture
        .sql("UPDATE audit_chain_state SET predates_max_id = predates_max_id + 1")
        .await;
    fixture
        .assert_problem(ChainProblemKind::HeadAltered, None)
        .await;
    fixture.done().await;
}

#[tokio::test]
async fn deleting_an_account_is_not_tampering() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql("INSERT INTO users(id,name,email) VALUES(901,'A','a@example.com'),(902,'B','b@example.com')")
        .await;
    let audit = fixture.audit_service();
    for user_id in [901, 902] {
        audit
            .create_audit_log_typed(&Operation {
                user_id: Some(user_id),
                ip_address: None,
            })
            .await
            .unwrap();
    }
    fixture.chain.seal_pending().await.unwrap();
    fixture.sql("DELETE FROM users WHERE id = 901").await;
    assert_eq!(
        fixture
            .number("SELECT count(*) FROM audit_logs WHERE user_id IS NULL")
            .await,
        1
    );
    fixture.assert_intact(2).await;
    // The deleted account does not excuse an edit of the same row.
    fixture
        .sql("UPDATE audit_logs SET data = '{}' WHERE user_id IS NULL")
        .await;
    fixture
        .assert_problem(ChainProblemKind::RowAltered, Some(1))
        .await;
    drop(audit);
    fixture.done().await;
}

#[tokio::test]
async fn retention_is_not_tampering_and_its_links_collapse() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let old = PERMISSION_DENIED_RETENTION_DAYS + 1;
    fixture.write(1).await; // 1
    fixture.write_denials(3, old).await; // 2-4
    fixture.write(1).await; // 5
    fixture.write_denials(2, old).await; // 6-7
    fixture.write_denials(1, 1).await; // 8, not expired
    fixture.chain.seal_pending().await.unwrap();

    let audit = fixture.audit_service();
    let cutoff = Utc::now() - chrono::Duration::days(PERMISSION_DENIED_RETENTION_DAYS);
    let pruned = audit
        .prune_permission_denied_before(cutoff, PERMISSION_DENIED_PRUNE_BATCH_SIZE)
        .await
        .unwrap();
    assert_eq!(pruned, 5);
    // Before the links are collapsed, and after.
    let result = fixture.assert_intact(8).await;
    assert_eq!(result.entries_expired, 5);
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 5);
    let result = fixture.assert_intact(8).await;
    assert_eq!(result.entries_expired, 5);
    let links = "SELECT count(*) FROM audit_chain_links";
    assert_eq!(fixture.number(links).await, 5, "two runs and three entries");
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 0);

    // A denial that has not expired is protected like any other row.
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    fixture
        .assert_problem(ChainProblemKind::RowMissing, Some(8))
        .await;
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 0);
    drop(audit);
    fixture.done().await;
}

/// Linking stood still for longer than retention keeps a denial. The queue
/// still knows what the deleted row was, so only the denial is explained.
#[tokio::test]
async fn a_row_retention_removes_before_it_is_linked_is_explained() {
    let Some(fixture) = Fixture::with_rows(1).await else {
        return;
    };
    fixture
        .write_denials(2, PERMISSION_DENIED_RETENTION_DAYS + 1)
        .await;
    fixture.write(1).await;
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 3);
    assert_eq!(fixture.assert_intact(4).await.entries_expired, 2);
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 2);
    assert_eq!(fixture.assert_intact(4).await.entries_expired, 2);
    fixture.done().await;
}

/// Runs that touch become one, so a flood of denials leaves one link.
#[tokio::test]
async fn neighbouring_expired_runs_are_merged() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .write_denials(500, PERMISSION_DENIED_RETENTION_DAYS + 1)
        .await;
    fixture.chain.seal_pending().await.unwrap();
    let expire = |seqs: &str| {
        format!(
            "DELETE FROM audit_logs WHERE id IN \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq BETWEEN {seqs})"
        )
    };
    // Out of order: the middle joins what is already on both sides.
    for (seqs, collapsed) in [
        ("1 AND 100", 100),
        ("301 AND 500", 200),
        ("101 AND 300", 200),
    ] {
        fixture.sql(&expire(seqs)).await;
        assert_eq!(fixture.chain.collapse_expired().await.unwrap(), collapsed);
        fixture.assert_intact(500).await;
    }
    assert_eq!(
        fixture
            .number("SELECT count(*) FROM audit_chain_links")
            .await,
        1
    );
    fixture.write(1).await;
    fixture.chain.seal_pending().await.unwrap();
    fixture.assert_intact(501).await;
    fixture.done().await;
}

/// Relabelling a link as an expired denial does not excuse deleting its row,
/// and collapsing does not wash it.
#[tokio::test]
async fn a_link_relabelled_as_expired_is_reported_and_kept() {
    let Some(fixture) = Fixture::with_rows(3).await else {
        return;
    };
    fixture
        .sql(
            "DELETE FROM audit_logs WHERE id = \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq = 2); \
             UPDATE audit_chain_links SET operation_type = 'PERMISSION_DENIED', \
             audit_date = now() - interval '1 year' WHERE seq = 2",
        )
        .await;
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 0);
    fixture
        .assert_problem(ChainProblemKind::EntryAltered, Some(2))
        .await;
    fixture.done().await;
}

/// A page that ends inside what retention then merges carries on.
#[tokio::test]
async fn a_verification_continues_across_a_collapse() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .write_denials(1_500, PERMISSION_DENIED_RETENTION_DAYS + 1)
        .await;
    fixture.write(1).await;
    fixture.chain.seal_pending().await.unwrap();
    let limits = PageLimits {
        items: 1,
        time: Duration::from_secs(60),
    };
    let first = fixture.chain.verify_within(None, limits).await.unwrap();
    assert_eq!(first.status, ChainStatus::Incomplete);
    assert_eq!(first.next_cursor.as_deref(), Some("entry:1000"));
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    fixture.chain.collapse_expired().await.unwrap();
    let rest = fixture.page(first.next_cursor.as_deref()).await;
    assert_eq!(rest.first_problem, None);
    assert_eq!(rest.status, ChainStatus::Intact);
    assert_eq!(first.entries_checked + rest.entries_checked, 1_501);
    fixture.done().await;
}

/// What the chain alone cannot show: someone who kept an old head, or holds
/// the key, rewinds the log. An export made before has entries this log lacks.
#[tokio::test]
async fn a_rewound_log_verifies_alone_and_differs_from_an_export() {
    let Some(fixture) = Fixture::with_rows(2).await else {
        return;
    };
    fixture
        .sql("CREATE TABLE old_head AS SELECT * FROM audit_chain_state")
        .await;
    fixture.write(2).await;
    let kept = fixture.export().await;
    fixture
        .sql(
            "DELETE FROM audit_logs WHERE id IN \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq > 2); \
             DELETE FROM audit_chain_links WHERE seq > 2; DELETE FROM audit_chain_state; \
             INSERT INTO audit_chain_state SELECT * FROM old_head",
        )
        .await;
    fixture.assert_intact(2).await;
    let head = |export: &[serde_json::Value]| export.last().unwrap()["head_hash"].clone();
    assert_eq!(kept.last().unwrap()["head_seq"], 4);
    assert_eq!(fixture.export().await.last().unwrap()["head_seq"], 2);

    // New rows fill the same positions with other content.
    fixture.write(2).await;
    let now = fixture.export().await;
    fixture.assert_intact(4).await;
    assert_eq!(now.last().unwrap()["head_seq"], 4);
    assert_ne!(head(&now), head(&kept));
    fixture.done().await;
}

/// With the wrong encryption_key file no key is made: the chain would keep it,
/// and could not read it once the right file is back.
#[tokio::test]
async fn no_key_is_made_while_the_encryption_key_does_not_fit() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture
        .sql(
            "INSERT INTO encryption_key_doubts (id, key_refs, judged_by, unopened_columns, \
             values_opened, values_tried, noted_at, last_start_at) \
             VALUES (1, '[]', '[]', '[]', 0, 1, now(), now())",
        )
        .await;
    fixture.write(2).await;
    assert!(matches!(
        fixture.chain.seal_pending().await,
        Err(ChainError::InstallationKeyDoubted)
    ));
    let made = "SELECT count(*) FROM audit_chain_state WHERE signing_key_encrypted IS NOT NULL";
    assert_eq!(fixture.number(made).await, 0);
    let queued = "SELECT count(*) FROM audit_chain_pending";
    assert_eq!(fixture.number(queued).await, 2);

    // The right file is back: the rows written meanwhile are linked.
    fixture.sql("DELETE FROM encryption_key_doubts").await;
    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 2);
    fixture.assert_intact(2).await;
    fixture.done().await;
}

#[tokio::test]
async fn an_unusable_key_is_reported_and_never_replaced() {
    let Some(fixture) = Fixture::with_rows(2).await else {
        return;
    };
    // Another encryption key, as after restoring a database elsewhere.
    let elsewhere = ChainService::new(fixture.db(), encryption("two"));
    let page = elsewhere.verify(None).await.unwrap();
    assert_eq!(page.status, ChainStatus::Broken);
    assert_eq!(
        page.first_problem.unwrap().kind,
        ChainProblemKind::KeyUnusable
    );
    // The key removed: a new one would make every entry look forged, or a
    // forged chain look genuine.
    fixture
        .sql("UPDATE audit_chain_state SET signing_key_encrypted = NULL")
        .await;
    fixture.write(1).await;
    assert!(matches!(
        fixture.chain.seal_pending().await,
        Err(ChainError::KeyMissing { head_seq: 2 })
    ));
    fixture
        .assert_problem(ChainProblemKind::KeyUnusable, None)
        .await;
    fixture.sql("DELETE FROM audit_chain_state").await;
    fixture
        .assert_problem(ChainProblemKind::KeyUnusable, None)
        .await;
    drop(elsewhere);
    fixture.done().await;
}

#[tokio::test]
async fn an_export_carries_every_row_and_a_chain_that_can_be_recomputed() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let payload = r#"{"text":"line\nbreak, \"quotes\" and ünïcode",  "spaced" : 1}"#;
    fixture
        .db()
        .execute(statement(
            "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
             VALUES('fixture','FIXTURE',$1,now(),now())",
            [payload.into()],
        ))
        .await
        .unwrap();
    // More rows than one batch takes, and more payload than one batch holds.
    fixture.write(450).await;
    fixture
        .sql(
            "INSERT INTO audit_logs(user_agent,operation_type,data,audit_date,created_at) \
             SELECT 'fixture','LARGE',repeat('x', 3000000),now(),now() \
             FROM generate_series(1,3)",
        )
        .await;
    // Not linked yet: the export links them first.
    let export = fixture.export().await;
    let (header, trailer) = (&export[0], export.last().unwrap());
    assert_eq!(header["format"], EXPORT_FORMAT);
    assert_eq!(trailer["type"], "trailer");
    assert_eq!(trailer["lines"], export.len() as u64 - 1);
    assert_eq!(trailer["pending"], 0);
    assert_eq!(trailer["head_seq"], 454);
    assert_eq!(export[1]["row"]["data"], payload);

    use sha2::{Digest, Sha256};
    let mut previous = hex::encode(GENESIS);
    for (index, line) in export[1..export.len() - 1].iter().enumerate() {
        let text = |field: &str| line[field].as_str().unwrap().to_string();
        let row = &line["row"];
        assert_eq!(line["seq"], index as i64 + 1);
        assert_eq!(line["row_state"], "unchanged");
        assert_eq!(text("prev_hash"), previous);
        let time = |value: &serde_json::Value| {
            DateTime::parse_from_rfc3339(value.as_str().unwrap())
                .unwrap()
                .to_utc()
        };
        let content = RowContent {
            id: row["id"].as_i64().unwrap() as i32,
            operation_type: row["operation_type"].as_str().unwrap(),
            user_id: None,
            user_agent: row["user_agent"].as_str().unwrap(),
            ip_address: None,
            audit_date: time(&row["audit_date"]),
            created_at: time(&row["created_at"]),
            data_sha256: &Sha256::digest(row["data"].as_str().unwrap()),
        }
        .hash();
        assert_eq!(text("content_hash"), hex::encode(content));
        previous = text("hash");
    }
    assert_eq!(trailer["head_hash"], previous);
    fixture.done().await;
}

/// Retention merges entries an export has already written with ones it has not.
/// The export repeats the start of the run and misses nothing.
#[tokio::test]
async fn an_export_continues_across_a_collapse() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    fixture.write(1).await;
    fixture
        .write_denials(300, PERMISSION_DENIED_RETENTION_DAYS + 1)
        .await;
    fixture.write(1).await;
    let mut stream = Box::pin(fixture.chain.clone().export().await.unwrap());
    let header = stream.try_next().await.unwrap().unwrap();
    assert_eq!(header.iter().filter(|byte| **byte == b'\n').count(), 1);
    let first = stream.try_next().await.unwrap().unwrap();
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 300);
    let rest: Vec<Bytes> = stream.try_collect().await.unwrap();
    let parse = |bytes: &[u8]| -> Vec<serde_json::Value> {
        std::str::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    assert_eq!(parse(&first).last().unwrap()["seq"], 200);
    let rest = parse(&rest.concat());
    assert_eq!(rest.len(), 3, "the run, the last entry and the trailer");
    assert_eq!(rest[0]["type"], "expired");
    assert_eq!(
        (&rest[0]["seq"], &rest[0]["last_seq"]),
        (&2.into(), &301.into())
    );
    assert_eq!(rest[1]["seq"], 302);
    assert_eq!(rest[1]["prev_hash"], rest[0]["hash"]);
    assert_eq!(rest[2]["head_seq"], 302);
    assert_eq!(rest[2]["ends_at_sealed_head"], true);
    fixture.done().await;
}

/// A log written faster than a client reads it. The export ends at the entry
/// that was last when it began, and later rows are left to the next one.
#[tokio::test]
async fn an_export_does_not_follow_a_log_that_keeps_growing() {
    let Some(fixture) = Fixture::with_rows(EXPORT_ROWS).await else {
        return;
    };
    let mut stream = Box::pin(fixture.chain.clone().export().await.unwrap());
    let mut bytes = Vec::new();
    let mut batches = 0;
    while let Some(batch) = stream.try_next().await.unwrap() {
        bytes.extend_from_slice(&batch);
        batches += 1;
        assert!(batches < 10, "the export follows the writer");
        fixture.write(EXPORT_ROWS).await;
        fixture.chain.seal_pending().await.unwrap();
    }
    let lines: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len() as i64, EXPORT_ROWS + 2);
    let (trailer, last) = (&lines[lines.len() - 1], &lines[lines.len() - 2]);
    assert_eq!(trailer["type"], "trailer");
    assert_eq!(trailer["head_seq"], EXPORT_ROWS);
    assert_eq!(trailer["head_hash"], last["hash"]);
    assert_eq!(trailer["pending"], 0);
    fixture.done().await;
}

/// More than one batch of an export.
const EXPORT_ROWS: i64 = 250;

/// The rows and entries at the end are gone, and what is left joins. Only the
/// sealed head shows it, so the export has to say it.
#[tokio::test]
async fn an_export_of_a_log_cut_short_says_so() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let said = |export: &[serde_json::Value]| export.last().unwrap()["ends_at_sealed_head"].clone();
    assert_eq!(said(&fixture.export().await), true, "nothing to cut yet");
    fixture.write(3).await;
    assert_eq!(said(&fixture.export().await), true);
    fixture
        .sql(
            "DELETE FROM audit_logs WHERE id = \
             (SELECT audit_log_id FROM audit_chain_links WHERE seq = 3); \
             DELETE FROM audit_chain_links WHERE seq = 3",
        )
        .await;
    let export = fixture.export().await;
    assert_eq!(export.last().unwrap()["head_seq"], 2);
    assert_eq!(said(&export), false);
    // Moving the record back as well breaks its seal.
    fixture
        .sql(
            "UPDATE audit_chain_state SET head_seq = 2, \
             head_hash = (SELECT hash FROM audit_chain_links WHERE seq = 2)",
        )
        .await;
    assert_eq!(said(&fixture.export().await), false);
    fixture.done().await;
}

/// The entries at the end are removed while an export runs, and its sealed head
/// is left alone. The lines join, so the trailer has to say the end is missing.
#[tokio::test]
async fn an_export_whose_end_is_removed_while_it_runs_says_so() {
    let Some(fixture) = Fixture::with_rows(EXPORT_ROWS).await else {
        return;
    };
    let mut stream = Box::pin(fixture.chain.clone().export().await.unwrap());
    // The header, then the first batch of entries.
    let mut bytes = stream.try_next().await.unwrap().unwrap().to_vec();
    bytes.extend_from_slice(&stream.try_next().await.unwrap().unwrap());
    fixture
        .sql(&format!(
            "DELETE FROM audit_chain_links WHERE seq > {}",
            EXPORT_ROWS - 10
        ))
        .await;
    while let Some(batch) = stream.try_next().await.unwrap() {
        bytes.extend_from_slice(&batch);
    }
    let trailer: serde_json::Value =
        serde_json::from_str(std::str::from_utf8(&bytes).unwrap().lines().last().unwrap()).unwrap();
    assert_eq!(trailer["type"], "trailer");
    assert_eq!(trailer["head_seq"], EXPORT_ROWS - 10);
    assert_eq!(trailer["ends_at_sealed_head"], false);
    fixture.done().await;
}

/// Rows linked after a verification passed the entries are not vouched for: it
/// reports the last entry it checked, not the newest one.
#[tokio::test]
async fn a_verification_reports_the_end_it_checked() {
    let Some(fixture) = Fixture::with_rows(2).await else {
        return;
    };
    let limits = PageLimits {
        items: 2,
        time: Duration::from_secs(60),
    };
    let first = fixture.chain.verify_within(None, limits).await.unwrap();
    assert_eq!(first.head.as_ref().unwrap().seq, 2);
    let mut cursor = first.next_cursor;
    assert!(cursor.is_some());
    fixture.write(1).await;
    fixture.chain.seal_pending().await.unwrap();
    let mut last = first.head;
    while let Some(next) = cursor {
        let page = fixture
            .chain
            .verify_within(Some(&next), limits)
            .await
            .unwrap();
        // Entries found before the phase ended were checked, and are the end.
        assert_eq!(page.head.is_some(), page.entries_checked > 0);
        last = page.head.or(last);
        cursor = page.next_cursor;
    }
    let row_phase = fixture.page(Some("row:0")).await;
    assert_eq!(row_phase.status, ChainStatus::Intact);
    assert_eq!(row_phase.head, None);
    assert_eq!(last.unwrap().seq, 3);
    fixture.done().await;
}

/// Retention merges the last entry of an export into a run that ends after it.
/// The run is exported whole, because its seal covers all of it.
#[tokio::test]
async fn an_export_ends_after_a_run_that_grew_past_its_end() {
    let Some(fixture) = Fixture::with_rows(EXPORT_ROWS).await else {
        return;
    };
    let old = PERMISSION_DENIED_RETENTION_DAYS + 1;
    fixture.write_denials(2, old).await;
    let mut stream = Box::pin(fixture.chain.clone().export().await.unwrap());
    let mut bytes = stream.try_next().await.unwrap().unwrap().to_vec();
    fixture.write_denials(3, old).await;
    fixture.write(1).await;
    fixture.chain.seal_pending().await.unwrap();
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 5);
    while let Some(batch) = stream.try_next().await.unwrap() {
        bytes.extend_from_slice(&batch);
    }
    let lines: Vec<serde_json::Value> = std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let (trailer, run) = (&lines[lines.len() - 1], &lines[lines.len() - 2]);
    assert_eq!(run["type"], "expired");
    assert_eq!(run["seq"], EXPORT_ROWS + 1);
    assert_eq!(run["last_seq"], EXPORT_ROWS + 5);
    assert_eq!(trailer["head_seq"], EXPORT_ROWS + 5);
    assert_eq!(trailer["ends_at_sealed_head"], true);
    assert_eq!(trailer["head_hash"], run["hash"]);
    fixture.done().await;
}

/// The rows a long log had before the upgrade are counted over several pages,
/// and a row no entry covers is exported although it is behind many that have one.
#[tokio::test]
async fn a_long_log_is_stepped_through() {
    let Some(fixture) = Fixture::new().await else {
        return;
    };
    let before = WINDOW_ROWS + 1;
    fixture.write(before).await;
    fixture
        .sql(
            "DELETE FROM audit_chain_pending; UPDATE audit_chain_state \
             SET predates_max_id = (SELECT max(id) FROM audit_logs)",
        )
        .await;
    let limits = PageLimits {
        items: 1,
        time: Duration::from_secs(60),
    };
    let first = fixture.chain.verify_within(None, limits).await.unwrap();
    assert_eq!(first.rows_before_chain, WINDOW_ROWS);
    assert_eq!(first.status, ChainStatus::Incomplete);
    assert!(first.next_cursor.is_some());
    let result = fixture.verify().await;
    assert_eq!(result.rows_before_chain, before);
    assert_eq!(result.status, ChainStatus::NotStarted);

    // As if every row were newer than the chain and linked, except the last.
    fixture
        .sql(
            "UPDATE audit_chain_state SET predates_max_id = 0; \
             INSERT INTO audit_chain_pending(audit_log_id, operation_type, audit_date) \
             SELECT id, operation_type, audit_date FROM audit_logs WHERE id < (SELECT max(id) FROM audit_logs)",
        )
        .await;
    let export = fixture.export().await;
    let unchained: Vec<_> = export
        .iter()
        .filter(|line| line["type"] == "unchained_row")
        .collect();
    assert_eq!(unchained.len(), 1);
    assert_eq!(unchained[0]["predates_chain"], false);
    fixture.done().await;
}

/// A read that the database does not answer ends, and gives its place back.
#[tokio::test]
async fn a_read_that_hangs_is_given_up() {
    let Some(fixture) = Fixture::with_rows(1).await else {
        return;
    };
    let long = Duration::from_secs(30);
    let short = Duration::from_millis(200);
    for (statement, step) in [(short, long), (long, short)] {
        let mut chain = ChainService::new(fixture.db(), encryption("one"));
        chain.wait_limits = WaitLimits { statement, step };
        let chain = Arc::new(chain);
        let mut export = Box::pin(chain.clone().export().await.unwrap());
        export.try_next().await.unwrap().expect("the header");

        let db = fixture.db();
        let blocker = db.begin().await.unwrap();
        blocker
            .execute_unprepared("LOCK TABLE audit_chain_links IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let errors = [
            chain.verify(None).await.err().unwrap(),
            export.try_next().await.err().unwrap(),
        ];
        assert!(started.elapsed() < Duration::from_secs(10));
        for error in errors {
            assert_eq!(
                matches!(error, ChainError::TimedOut { .. }),
                step == short,
                "{error}"
            );
        }
        blocker.rollback().await.unwrap();
        drop(export);
        assert_eq!(chain.exports.available_permits(), MAX_CONCURRENT_EXPORTS);
        assert_eq!(
            chain.verifications.available_permits(),
            MAX_CONCURRENT_VERIFICATIONS
        );
        assert_eq!(
            chain.verify(None).await.unwrap().status,
            ChainStatus::Intact
        );
    }
    fixture.done().await;
}

/// Linking and collapsing wait for the same database. A pass that gets no
/// answer ends, and the next one finds everything still to be done.
#[tokio::test]
async fn background_work_that_hangs_is_given_up_and_repeated() {
    let Some(fixture) = Fixture::with_rows(1).await else {
        return;
    };
    fixture
        .write_denials(1, PERMISSION_DENIED_RETENTION_DAYS + 1)
        .await;
    fixture.chain.seal_pending().await.unwrap();
    fixture
        .sql("DELETE FROM audit_logs WHERE operation_type = 'PERMISSION_DENIED'")
        .await;
    fixture.write(1).await;
    let mut hasty = ChainService::new(fixture.db(), encryption("one"));
    hasty.wait_limits.step = Duration::from_millis(200);

    let db = fixture.db();
    let blocker = db.begin().await.unwrap();
    blocker
        .execute_unprepared("LOCK TABLE audit_chain_state IN ACCESS EXCLUSIVE MODE")
        .await
        .unwrap();
    let sealed = hasty.seal_pending().await;
    assert!(
        matches!(sealed, Err(ChainError::TimedOut { .. })),
        "{sealed:?}"
    );
    let collapsed = hasty.collapse_expired().await;
    assert!(
        matches!(collapsed, Err(ChainError::TimedOut { .. })),
        "{collapsed:?}"
    );
    blocker.rollback().await.unwrap();

    assert_eq!(fixture.chain.seal_pending().await.unwrap(), 1);
    assert_eq!(fixture.chain.collapse_expired().await.unwrap(), 1);
    fixture.assert_intact(3).await;
    drop(hasty);
    fixture.done().await;
}

/// Exports are bounded, and a dropped one frees its place.
#[tokio::test]
async fn only_a_few_exports_run_at_once() {
    let Some(fixture) = Fixture::with_rows(1).await else {
        return;
    };
    let mut running = Vec::new();
    for _ in 0..MAX_CONCURRENT_EXPORTS {
        running.push(fixture.chain.clone().export().await.unwrap());
    }
    assert!(matches!(
        fixture.chain.clone().export().await.err(),
        Some(ChainError::Busy { .. })
    ));
    running.pop();
    assert_eq!(fixture.export().await.len(), 3);
    drop(running);
    fixture.done().await;
}
