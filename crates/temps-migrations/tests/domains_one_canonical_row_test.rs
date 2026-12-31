// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `m20261222_000001_domains_one_canonical_row` on a real database: an
//! upgrade from the schema before it, seeded with the case-variant rows
//! older builds stored, then down and up again.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration-test helpers: panicking is how a test fails"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "integration test: reads fixture configuration from the environment"
)]
use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement, TransactionTrait};
use sea_orm_migration::MigratorTrait;
use temps_migrations::Migrator;
use temps_test_containers::TestContainerExt;
use testcontainers::{core::WaitFor, runners::AsyncRunner, GenericImage, ImageExt};

const MIGRATION: &str = "m20261222_000001_domains_one_canonical_row";

fn pg() -> sea_orm::DatabaseBackend {
    sea_orm::DatabaseBackend::Postgres
}

/// A `domains` row as older builds stored it. `expires_in_days` None leaves
/// the row without an expiry; `certificate` None leaves it without a
/// certificate and key.
async fn insert_row(
    db: &DatabaseConnection,
    domain: &str,
    status: &str,
    method: &str,
    certificate: Option<&str>,
    expires_in_days: Option<i32>,
    updated_days_ago: i32,
) -> anyhow::Result<i32> {
    let key = certificate.map(|pem| format!("encrypted-key-for-{pem}"));
    let row = db
        .query_one(Statement::from_sql_and_values(
            pg(),
            "INSERT INTO domains
                 (domain, status, verification_method, is_wildcard, certificate, private_key,
                  expiration_time, created_at, updated_at)
             VALUES ($1, $2, $3, false, $4, $5,
                     CASE WHEN $6::int IS NULL THEN NULL
                          ELSE now() + make_interval(days => $6::int) END,
                     now() - interval '30 days',
                     now() - make_interval(days => $7))
             RETURNING id",
            [
                domain.into(),
                status.into(),
                method.into(),
                certificate.map(str::to_string).into(),
                key.into(),
                expires_in_days.into(),
                updated_days_ago.into(),
            ],
        ))
        .await?
        .expect("insert returns the row");
    Ok(row.try_get("", "id")?)
}

#[derive(Debug, PartialEq)]
struct Row {
    domain: String,
    status: String,
    certificate: Option<String>,
    private_key: Option<String>,
    superseded: bool,
    superseded_by_id: Option<i32>,
    original_domain: Option<String>,
}

async fn row(db: &DatabaseConnection, id: i32) -> anyhow::Result<Row> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            pg(),
            "SELECT domain, status, certificate, private_key,
                    superseded_at IS NOT NULL AS superseded, superseded_by_id, original_domain
               FROM domains WHERE id = $1",
            [id.into()],
        ))
        .await?
        .unwrap_or_else(|| panic!("domains row {id} was deleted"));
    Ok(Row {
        domain: row.try_get("", "domain")?,
        status: row.try_get("", "status")?,
        certificate: row.try_get("", "certificate")?,
        private_key: row.try_get("", "private_key")?,
        superseded: row.try_get("", "superseded")?,
        superseded_by_id: row.try_get("", "superseded_by_id")?,
        original_domain: row.try_get("", "original_domain")?,
    })
}

/// What a row holds that the migration must not touch: status,
/// certificate and key. Readable on either side of the migration.
async fn payload(
    db: &DatabaseConnection,
    id: i32,
) -> anyhow::Result<(String, Option<String>, Option<String>)> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            pg(),
            "SELECT status, certificate, private_key FROM domains WHERE id = $1",
            [id.into()],
        ))
        .await?
        .unwrap_or_else(|| panic!("domains row {id} was deleted"));
    Ok((
        row.try_get("", "status")?,
        row.try_get("", "certificate")?,
        row.try_get("", "private_key")?,
    ))
}

async fn name_of(db: &DatabaseConnection, id: i32) -> anyhow::Result<String> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            pg(),
            "SELECT domain FROM domains WHERE id = $1",
            [id.into()],
        ))
        .await?
        .unwrap_or_else(|| panic!("domains row {id} was deleted"));
    Ok(row.try_get("", "domain")?)
}

async fn scalar_i32(db: &DatabaseConnection, sql: &str, id: i32) -> anyhow::Result<Option<i32>> {
    let row = db
        .query_one(Statement::from_sql_and_values(pg(), sql, [id.into()]))
        .await?
        .expect("the referencing row survives");
    Ok(row.try_get_by_index(0)?)
}

async fn count(db: &DatabaseConnection, sql: &str) -> anyhow::Result<i64> {
    let row = db
        .query_one(Statement::from_string(pg(), sql.to_string()))
        .await?
        .expect("count returns a row");
    Ok(row.try_get_by_index(0)?)
}

async fn column_exists(db: &DatabaseConnection, table: &str, column: &str) -> anyhow::Result<bool> {
    let row = db
        .query_one(Statement::from_sql_and_values(
            pg(),
            "SELECT EXISTS (SELECT 1 FROM information_schema.columns
                             WHERE table_name = $1 AND column_name = $2)",
            [table.into(), column.into()],
        ))
        .await?
        .expect("exists returns a row");
    Ok(row.try_get_by_index(0)?)
}

/// The rows a fixture stores, by what each case expects of the migration.
struct Fixture {
    /// Lone mixed-case row: lowercased, stays live.
    solo: i32,
    /// Lone row with a trailing dot: canonicalized, stays live.
    trailing_dot: i32,
    /// Other whitespace than spaces around the name.
    leading_tab: i32,
    /// Pair: the lowercase row is active and current, the mixed-case row
    /// expired. The lowercase one stays live.
    pair_current: i32,
    pair_expired: i32,
    /// Pair: only the mixed-case row holds a certificate and key.
    keys_empty: i32,
    keys_holder: i32,
    /// Triple: the latest expiry among serving rows wins.
    tri_failed: i32,
    tri_sooner: i32,
    tri_latest: i32,
    /// A manually imported multi-SAN certificate next to an HTTP-01 legacy
    /// row that never got one.
    shop_imported: i32,
    shop_legacy: i32,
    /// Not ASCII: left exactly as it is.
    non_ascii: i32,
}

async fn seed(db: &DatabaseConnection) -> anyhow::Result<Fixture> {
    Ok(Fixture {
        solo: insert_row(
            db,
            "Solo.Example.test",
            "active",
            "http-01",
            Some("solo"),
            Some(40),
            3,
        )
        .await?,
        trailing_dot: insert_row(db, "dot.example.test.", "pending", "http-01", None, None, 3)
            .await?,
        leading_tab: insert_row(
            db,
            "\t Tab.Example.test\n",
            "pending",
            "http-01",
            None,
            None,
            3,
        )
        .await?,
        pair_current: insert_row(
            db,
            "pair.example.test",
            "active",
            "http-01",
            Some("pair-current"),
            Some(60),
            9,
        )
        .await?,
        pair_expired: insert_row(
            db,
            "Pair.Example.test",
            "active",
            "http-01",
            Some("pair-expired"),
            Some(-1),
            0,
        )
        .await?,
        keys_empty: insert_row(db, "keys.example.test", "pending", "http-01", None, None, 0)
            .await?,
        keys_holder: insert_row(
            db,
            "Keys.Example.test",
            "active",
            "http-01",
            Some("keys-holder"),
            Some(20),
            5,
        )
        .await?,
        tri_failed: insert_row(db, "tri.example.test", "failed", "http-01", None, None, 0).await?,
        tri_sooner: insert_row(
            db,
            "Tri.example.test",
            "active",
            "http-01",
            Some("tri-sooner"),
            Some(30),
            1,
        )
        .await?,
        tri_latest: insert_row(
            db,
            "TRI.EXAMPLE.TEST",
            "active",
            "dns-01",
            Some("tri-latest"),
            Some(90),
            7,
        )
        .await?,
        shop_imported: insert_row(
            db,
            "Shop.Example.test",
            "active",
            "manual",
            Some("shop-multi-san"),
            Some(200),
            10,
        )
        .await?,
        shop_legacy: insert_row(db, "shop.example.test", "pending", "http-01", None, None, 0)
            .await?,
        non_ascii: insert_row(
            db,
            "Bücher.Example.test",
            "pending",
            "http-01",
            None,
            None,
            0,
        )
        .await?,
    })
}

/// What references a domain row by id, seeded against `fixture`.
struct References {
    /// Custom domain on the superseded `keys` row, for that same hostname:
    /// moves to the live row.
    custom_same_host: i32,
    /// Custom domain on the superseded `tri` row for another hostname:
    /// stays where it was.
    custom_other_host: i32,
    /// Status page binding for `tri` on a superseded row: keeps the row it
    /// owns.
    status_binding: i32,
    /// A Traefik route's claim on the superseded `keys` row: keeps the row it
    /// owns, and gains no right over the live one.
    traefik_claim: i32,
    /// An ACME order of a superseded row: stays with it.
    order: i32,
}

async fn insert_returning(
    db: &impl ConnectionTrait,
    sql: &str,
    values: Vec<sea_orm::Value>,
) -> anyhow::Result<i32> {
    let row = db
        .query_one(Statement::from_sql_and_values(pg(), sql, values))
        .await?
        .expect("insert returns the row");
    Ok(row.try_get("", "id")?)
}

async fn seed_references(conn: &DatabaseConnection, f: &Fixture) -> anyhow::Result<References> {
    // Only the references matter here: skip the project and page foreign
    // keys rather than build a project, environment and page for each.
    let txn = conn.begin().await?;
    let db = &txn;
    db.execute_unprepared("SET LOCAL session_replication_role = replica")
        .await?;
    let custom = "INSERT INTO project_custom_domains
                      (project_id, environment_id, domain, status, certificate_id,
                       created_at, updated_at)
                  VALUES (1, 1, $1, 'active', $2, now(), now()) RETURNING id";
    let custom_same_host = insert_returning(
        db,
        custom,
        vec!["Keys.example.test".into(), f.keys_empty.into()],
    )
    .await?;
    let custom_other_host = insert_returning(
        db,
        custom,
        vec!["www.tri.example.test".into(), f.tri_failed.into()],
    )
    .await?;
    let status_binding = insert_returning(
        db,
        "INSERT INTO status_page_domains
             (status_page_id, hostname, verification_method, domain_id, created_at, updated_at)
         VALUES (1, 'tri.example.test', 'http-01', $1, now(), now()) RETURNING id",
        vec![f.tri_sooner.into()],
    )
    .await?;
    let order = insert_returning(
        db,
        "INSERT INTO acme_orders
             (order_url, domain_id, email, status, identifiers, created_at, updated_at)
         VALUES ('https://acme.example.test/order/1', $1, 'ops@example.test', 'valid',
                 '[]'::json, now(), now()) RETURNING id",
        vec![f.pair_expired.into()],
    )
    .await?;
    let traefik_claim = insert_returning(
        db,
        "INSERT INTO traefik_route_certificates
             (host, cert_authorized, authorized_network, authorized_container_id,
              authorized_container_name, renewal_method, source, certificate_id,
              created_at, updated_at)
         VALUES ('keys.example.test', true, 'temps', 'abc123', 'whoami', 'http-01', 'imported',
                 $1, now(), now()) RETURNING id",
        vec![f.keys_empty.into()],
    )
    .await?;
    let refs = References {
        custom_same_host,
        custom_other_host,
        status_binding,
        traefik_claim,
        order,
    };
    txn.commit().await?;
    Ok(refs)
}

/// Traefik route claims nothing links, with the domain of their name: what
/// each case is, the claim, and the domain it must link after the upgrade.
async fn seed_failed_orders(
    db: &DatabaseConnection,
) -> anyhow::Result<Vec<(&'static str, i32, Option<i32>)>> {
    let mut seeded = Vec::new();
    for (n, (case, made_after, method, certificate, authorized, linked)) in [
        ("its first order failed", 2, "http-01", None, false, true),
        (
            "added by someone an hour later",
            3600,
            "http-01",
            None,
            false,
            false,
        ),
        (
            "there before the route asked",
            -60,
            "http-01",
            None,
            false,
            false,
        ),
        ("added for another method", 2, "dns-01", None, false, false),
        (
            "holds a certificate",
            2,
            "http-01",
            Some("theirs"),
            false,
            false,
        ),
        (
            "the route was authorized before",
            2,
            "http-01",
            None,
            true,
            false,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let host = format!("order{n}.example.test");
        let row = insert_row(db, &host, "pending", method, certificate, None, 0).await?;
        db.execute(Statement::from_sql_and_values(
            pg(),
            "UPDATE domains SET created_at = '2026-01-01'::timestamptz
                                             + make_interval(secs => $1::int) WHERE id = $2",
            [made_after.into(), row.into()],
        ))
        .await?;
        let claim = insert_returning(
            db,
            "INSERT INTO traefik_route_certificates
                 (host, cert_authorized, authorized_at, authorized_network,
                  authorized_container_id, authorized_container_name, renewal_method, source,
                  created_at, updated_at)
             VALUES ($1, false, CASE WHEN $2 THEN now() END, 'temps', 'abc123', 'whoami',
                     'http-01', 'acme', '2026-01-01', now()) RETURNING id",
            vec![host.into(), authorized.into()],
        )
        .await?;
        seeded.push((case, claim, linked.then_some(row)));
    }
    Ok(seeded)
}

async fn seed_copies(db: &DatabaseConnection) -> anyhow::Result<(i32, i32, i32)> {
    let copy = "INSERT INTO tls_acme_certificates (domain, certificate, private_key, expires_at, issued_at)
                VALUES ($1, 'copy-pem', 'copy-key', now() + interval '20 days', now())
                RETURNING id";
    let linked = insert_returning(db, copy, vec!["Keys.Example.test".into()]).await?;
    let orphan = insert_returning(db, copy, vec!["gone.example.test".into()]).await?;
    let tri = insert_returning(db, copy, vec!["TRI.EXAMPLE.TEST".into()]).await?;
    Ok((linked, orphan, tri))
}

/// `released`: rows the test deleted since seeding.
async fn assert_canonical(
    db: &DatabaseConnection,
    f: &Fixture,
    released: &[i32],
) -> anyhow::Result<()> {
    let live =
        |domain: &str, original: Option<&str>| (domain.to_string(), original.map(str::to_string));
    for (id, (domain, original)) in [
        (f.solo, live("solo.example.test", Some("Solo.Example.test"))),
        (
            f.trailing_dot,
            live("dot.example.test", Some("dot.example.test.")),
        ),
        (
            f.leading_tab,
            live("tab.example.test", Some("\t Tab.Example.test\n")),
        ),
        (f.pair_current, live("pair.example.test", None)),
        (
            f.keys_holder,
            live("keys.example.test", Some("Keys.Example.test")),
        ),
        (
            f.tri_latest,
            live("tri.example.test", Some("TRI.EXAMPLE.TEST")),
        ),
        (
            f.shop_imported,
            live("shop.example.test", Some("Shop.Example.test")),
        ),
    ] {
        let stored = row(db, id).await?;
        assert_eq!(stored.domain, domain, "row {id}");
        assert_eq!(stored.original_domain, original, "row {id}");
        assert!(!stored.superseded, "row {id} ({domain}) stays live");
    }

    // Superseded rows keep their spelling and point at the row chosen.
    for (id, spelling, live_id) in [
        (f.pair_expired, "Pair.Example.test", f.pair_current),
        (f.keys_empty, "keys.example.test", f.keys_holder),
        (f.tri_failed, "tri.example.test", f.tri_latest),
        (f.tri_sooner, "Tri.example.test", f.tri_latest),
        (f.shop_legacy, "shop.example.test", f.shop_imported),
    ] {
        if released.contains(&id) {
            continue;
        }
        let stored = row(db, id).await?;
        assert!(stored.superseded, "row {id} ({spelling}) is superseded");
        assert_eq!(stored.domain, spelling, "row {id} keeps its spelling");
        assert_eq!(stored.superseded_by_id, Some(live_id), "row {id}");
        assert_eq!(stored.original_domain, None, "row {id} was not renamed");
    }

    let non_ascii = row(db, f.non_ascii).await?;
    assert_eq!(non_ascii.domain, "Bücher.Example.test");
    assert!(!non_ascii.superseded);
    assert_eq!(non_ascii.original_domain, None);
    Ok(())
}

/// How many migrations are registered before the one under test, whatever is
/// appended after it.
fn migrations_before() -> u32 {
    Migrator::migrations()
        .iter()
        .position(|migration| migration.name() == MIGRATION)
        .expect("the migration is registered") as u32
}

/// Undo the migration under test, the last one these tests apply.
async fn roll_back(db: &DatabaseConnection) -> Result<(), sea_orm::DbErr> {
    let applied = Migrator::get_applied_migrations(db).await?.len() as u32;
    Migrator::down(db, Some(applied - migrations_before())).await
}

async fn start_database() -> anyhow::Result<
    Option<(
        testcontainers::ContainerAsync<GenericImage>,
        DatabaseConnection,
    )>,
> {
    if std::env::var("TEMPS_TEST_DATABASE_URL")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        eprintln!("Skipping domains canonical-row test: external database in use");
        return Ok(None);
    }
    let container = match GenericImage::new("timescale/timescaledb-ha", "pg18")
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_DB", "postgres")
        .with_env_var("POSTGRES_USER", "postgres")
        .with_env_var("POSTGRES_PASSWORD", "postgres")
        .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
        .with_cmd(vec![
            "postgres",
            "-c",
            "timescaledb.max_background_workers=0",
        ])
        .with_startup_timeout(std::time::Duration::from_secs(120))
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Skipping domains canonical-row test: Docker unavailable: {error}");
            return Ok(None);
        }
    };
    let port = container.get_host_port_ipv4(5432).await?;
    let database_url = format!("postgresql://postgres:postgres@localhost:{port}/postgres");
    tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
    let db = Database::connect(&database_url).await?;
    Ok(Some((container, db)))
}

#[tokio::test]
async fn upgrading_keeps_one_live_row_per_name_and_loses_nothing() -> anyhow::Result<()> {
    let Some((_container, db)) = start_database().await? else {
        return Ok(());
    };
    // The schema just before the migration.
    Migrator::up(&db, Some(migrations_before())).await?;

    let f = seed(&db).await?;
    let refs = seed_references(&db, &f).await?;
    let (linked_copy, orphan_copy, tri_copy) = seed_copies(&db).await?;
    let failed_orders = seed_failed_orders(&db).await?;
    let rows_before = count(&db, "SELECT count(*) FROM domains").await?;
    let mut before = Vec::new();
    for id in [
        f.pair_expired,
        f.keys_holder,
        f.tri_sooner,
        f.tri_latest,
        f.shop_imported,
    ] {
        before.push((id, payload(&db, id).await?));
    }

    Migrator::up(&db, Some(1)).await?;

    assert_canonical(&db, &f, &[]).await?;
    assert_eq!(
        count(&db, "SELECT count(*) FROM domains").await?,
        rows_before,
        "no row is deleted"
    );
    for (id, earlier) in before {
        assert_eq!(payload(&db, id).await?, earlier, "row {id} keeps its data");
    }

    // References that name the hostname the live row serves move to it;
    // the rest stay.
    let certificate_of = "SELECT certificate_id FROM project_custom_domains WHERE id = $1";
    assert_eq!(
        scalar_i32(&db, certificate_of, refs.custom_same_host).await?,
        Some(f.keys_holder)
    );
    assert_eq!(
        scalar_i32(&db, certificate_of, refs.custom_other_host).await?,
        Some(f.tri_failed)
    );
    assert_eq!(
        scalar_i32(
            &db,
            "SELECT domain_id FROM status_page_domains WHERE id = $1",
            refs.status_binding
        )
        .await?,
        Some(f.tri_sooner),
        "a status page binding keeps the row it owns and deletes on detach"
    );
    assert_eq!(
        scalar_i32(
            &db,
            "SELECT certificate_id FROM traefik_route_certificates WHERE id = $1",
            refs.traefik_claim
        )
        .await?,
        Some(f.keys_empty),
        "a Traefik claim never becomes the right to overwrite someone else's row"
    );
    for (case, claim, linked) in &failed_orders {
        assert_eq!(
            scalar_i32(
                &db,
                "SELECT certificate_id FROM traefik_route_certificates WHERE id = $1",
                *claim
            )
            .await?,
            *linked,
            "{case}"
        );
    }
    assert_eq!(
        scalar_i32(
            &db,
            "SELECT domain_id FROM acme_orders WHERE id = $1",
            refs.order
        )
        .await?,
        Some(f.pair_expired),
        "an order is the history of its own row"
    );

    // Certificate copies are linked by the exact name they carried, before
    // any rename; a copy no row carries stays unlinked.
    let copy_row = "SELECT domain_id FROM tls_acme_certificates WHERE id = $1";
    assert_eq!(
        scalar_i32(&db, copy_row, linked_copy).await?,
        Some(f.keys_holder)
    );
    assert_eq!(scalar_i32(&db, copy_row, orphan_copy).await?, None);
    assert_eq!(
        scalar_i32(&db, copy_row, tri_copy).await?,
        Some(f.tri_latest)
    );

    // The database now refuses a second live row for a name, in any case,
    // and a live row that is not lowercase.
    let duplicate = insert_row(
        &db,
        "solo.example.test",
        "pending",
        "http-01",
        None,
        None,
        0,
    )
    .await;
    let error = duplicate.expect_err("a second live row for the name is refused");
    assert!(
        error.to_string().contains("uq_domains_live_name"),
        "{error}"
    );
    let mixed = insert_row(&db, "New.Example.test", "pending", "http-01", None, None, 0).await;
    let error = mixed.expect_err("a live row is stored lowercase");
    assert!(
        error.to_string().contains("ck_domains_live_name_lowercase"),
        "{error}"
    );
    let fresh = insert_row(&db, "new.example.test", "pending", "http-01", None, None, 0).await?;

    // Detaching the status page releases its own (superseded) row only: the
    // live row for the same name and that row's certificate copy stay.
    db.execute(Statement::from_sql_and_values(
        pg(),
        "SELECT release_status_page_certificate($1)",
        [f.tri_sooner.into()],
    ))
    .await?;
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM domains WHERE id = {}", f.tri_sooner)
        )
        .await?,
        0,
        "the binding's own row is released"
    );
    assert_eq!(name_of(&db, f.tri_latest).await?, "tri.example.test");
    assert_eq!(
        scalar_i32(&db, copy_row, tri_copy).await?,
        Some(f.tri_latest),
        "the live row's certificate copy is not released with a duplicate"
    );

    // The live row is renewed: its new copy carries the lowercase name, which
    // the duplicate has after down.
    let renewed = scalar_i32(
        &db,
        "INSERT INTO tls_acme_certificates
             (domain, certificate, private_key, expires_at, issued_at, domain_id)
         VALUES ('keys.example.test', 'renewed-pem', 'renewed-key',
                 now() + interval '90 days', now(), $1)
         RETURNING id",
        f.keys_holder,
    )
    .await?
    .expect("the renewed copy");

    // Down restores every spelling and the exact UNIQUE; up again makes the
    // same choices.
    roll_back(&db).await?;
    assert!(!column_exists(&db, "domains", "superseded_at").await?);
    assert!(!column_exists(&db, "tls_acme_certificates", "domain_id").await?);
    for (id, spelling) in [
        (f.solo, "Solo.Example.test"),
        (f.trailing_dot, "dot.example.test."),
        (f.leading_tab, "\t Tab.Example.test\n"),
        (f.keys_holder, "Keys.Example.test"),
        (f.tri_latest, "TRI.EXAMPLE.TEST"),
        (f.shop_imported, "Shop.Example.test"),
        (fresh, "new.example.test"),
    ] {
        assert_eq!(name_of(&db, id).await?, spelling, "row {id}");
    }
    let exact = insert_row(&db, "TRI.EXAMPLE.TEST", "pending", "http-01", None, None, 0).await;
    assert!(
        exact.is_err(),
        "the exact UNIQUE (domain) is back after down"
    );

    Migrator::up(&db, Some(1)).await?;
    assert_canonical(&db, &f, &[f.tri_sooner]).await?;
    assert_eq!(
        scalar_i32(&db, copy_row, renewed).await?,
        Some(f.keys_holder),
        "a copy made while upgraded still belongs to the row it was made for"
    );
    assert_eq!(
        scalar_i32(&db, copy_row, linked_copy).await?,
        Some(f.keys_holder)
    );
    Ok(())
}

#[tokio::test]
async fn down_refuses_names_two_rows_would_share_and_changes_nothing() -> anyhow::Result<()> {
    let Some((_container, db)) = start_database().await? else {
        return Ok(());
    };
    Migrator::up(&db, Some(migrations_before())).await?;
    let empty = insert_row(
        &db,
        "keys.example.test",
        "pending",
        "http-01",
        None,
        None,
        0,
    )
    .await?;
    let holder = insert_row(
        &db,
        "Keys.Example.test",
        "active",
        "http-01",
        Some("keys-holder"),
        Some(20),
        5,
    )
    .await?;
    Migrator::up(&db, Some(1)).await?;
    assert!(row(&db, empty).await?.superseded);

    // After the upgrade the owner deletes the live row and adds the name
    // again: the new row and the superseded one share an exact spelling.
    db.execute(Statement::from_sql_and_values(
        pg(),
        "DELETE FROM domains WHERE id = $1",
        [holder.into()],
    ))
    .await?;
    let again = insert_row(
        &db,
        "keys.example.test",
        "pending",
        "http-01",
        None,
        None,
        0,
    )
    .await?;
    assert_eq!(
        row(&db, empty).await?.superseded_by_id,
        None,
        "the label falls back to the name once the chosen row is deleted"
    );
    assert!(row(&db, empty).await?.superseded, "the mark is permanent");

    let error = roll_back(&db)
        .await
        .expect_err("down cannot restore the exact UNIQUE");
    let message = error.to_string();
    assert!(message.contains("keys.example.test"), "{message}");
    assert!(message.contains(&format!("{empty}, {again}")), "{message}");
    assert!(message.contains("Nothing was changed"), "{message}");
    assert!(
        column_exists(&db, "domains", "superseded_at").await?,
        "the failed down rolled back"
    );
    assert!(row(&db, empty).await?.superseded);
    Ok(())
}
