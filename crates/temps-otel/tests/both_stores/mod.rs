// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Logs with ClickHouse turned on, against a real ClickHouse and a real
//! TimescaleDB: what one store answers, the two together answer too, however
//! the same records are spread over them (ADR-016, phase 3).
//!
//! Part of the `decode_to_store_test` binary, whose CI group has both
//! databases. Without Docker the tests say so and return.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use temps_otel::ingest::decode::{INGEST_ENVIRONMENT_ATTRIBUTE, SENTRY_ENVIRONMENT_ATTRIBUTE};
use temps_otel::log_attributes::{LogAttributeFilter, LogAttributeOperator, LogAttributeType};
use temps_otel::storage::clickhouse::{migrations, ClickHouseOtelConfig, ClickHouseOtelStorage};
use temps_otel::storage::timescaledb::TimescaleDbStorage;
use temps_otel::storage::OtelStorage;
use temps_otel::types::{
    IngestIdentity, LogDestinationQuery, LogQuery, LogRecord, LogSeverity, ReleaseSignalQuery,
    ResourceInfo,
};
use temps_workload::{WorkloadKind, WorkloadRef};
use uuid::Uuid;

const DATABASE: &str = "temps_otel_logs";
/// The oldest supported line with a maintained image, and the one the storage
/// suite uses.
const VERSIONS: [&str; 2] = ["24.8", "26.2.5"];

struct Stores {
    test_db: temps_test_utils::TestDatabase,
    postgres: Arc<TimescaleDbStorage>,
    config: ClickHouseOtelConfig,
    _container: Box<dyn std::any::Any + Send>,
}

impl Stores {
    async fn start(version: &str) -> Option<Self> {
        use temps_test_containers::TestContainerExt;
        use testcontainers::{
            core::{wait::HttpWaitStrategy, ContainerPort, WaitFor},
            runners::AsyncRunner,
            GenericImage, ImageExt,
        };
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(test_db) => test_db,
            Err(error) => {
                let error = format!("{error:#}");
                assert!(
                    temps_test_utils::is_container_runtime_unavailable(&error),
                    "TimescaleDB did not start: {error}"
                );
                eprintln!("Skipping: no TimescaleDB for the test ({error})");
                return None;
            }
        };
        let container = match GenericImage::new("clickhouse/clickhouse-server", version)
            .with_exposed_port(ContainerPort::Tcp(8123))
            .with_wait_for(WaitFor::http(
                HttpWaitStrategy::new("/ping")
                    .with_port(ContainerPort::Tcp(8123))
                    .with_expected_status_code(200u16),
            ))
            .with_env_var("CLICKHOUSE_DB", DATABASE)
            .with_env_var("CLICKHOUSE_PASSWORD", "test")
            .with_startup_timeout(std::time::Duration::from_secs(120))
            .with_test_labels()
            .start()
            .await
        {
            Ok(container) => container,
            Err(error) => {
                let error = error.to_string();
                assert!(
                    temps_test_utils::is_container_runtime_unavailable(&error),
                    "ClickHouse {version} did not start: {error}"
                );
                eprintln!("Skipping: no Docker for ClickHouse {version} ({error})");
                return None;
            }
        };
        let port = container.get_host_port_ipv4(8123).await.unwrap();
        let config = ClickHouseOtelConfig::new(
            format!("http://127.0.0.1:{port}"),
            DATABASE,
            "default",
            "test",
        );
        migrations::apply_migrations(&config.client(), DATABASE)
            .await
            .expect("ClickHouse migrations apply");
        let postgres = Arc::new(TimescaleDbStorage::with_config(
            test_db.connection_arc(),
            None,
            Some(1 << 30),
            None,
        ));
        Some(Self {
            test_db,
            postgres,
            config,
            _container: Box::new(container),
        })
    }

    /// The storage of a process that was just started with ClickHouse on.
    fn clickhouse(&self) -> ClickHouseOtelStorage {
        ClickHouseOtelStorage::new(
            self.config.clone(),
            self.postgres.clone(),
            Arc::new(temps_core::FixedRetentionResolver),
            None,
        )
    }

    async fn execute_ch(&self, sql: &str) {
        self.config.client().query(sql).execute().await.unwrap();
    }

    async fn execute_pg(&self, sql: &str) {
        let db = self.test_db.connection_arc();
        db.execute_unprepared(sql).await.unwrap();
    }

    async fn insert_id(&self, sql: &str) -> i32 {
        self.test_db
            .connection_arc()
            .query_one(Statement::from_string(DatabaseBackend::Postgres, sql))
            .await
            .unwrap()
            .unwrap()
            .try_get("", "id")
            .unwrap()
    }

    async fn clear(&self) {
        self.execute_pg("DELETE FROM otel_log_events").await;
        self.execute_pg("DELETE FROM otel_ingest_receipts").await;
        self.execute_ch("TRUNCATE TABLE log_events").await;
    }

    /// A project with a `Staging` environment that has one deployment:
    /// `(project, environment, deployment)`.
    async fn project(&self, slug: &str) -> (i32, i32, i32) {
        use sea_orm::{ActiveModelTrait, Set};
        let db = self.test_db.connection_arc();
        let project = temps_entities::projects::ActiveModel {
            name: Set(slug.into()),
            slug: Set(slug.into()),
            repo_name: Set("synthetic".into()),
            repo_owner: Set("synthetic".into()),
            directory: Set("/".into()),
            main_branch: Set("main".into()),
            preset: Set(temps_entities::preset::Preset::Dockerfile),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
        let environment = temps_entities::environments::ActiveModel {
            project_id: Set(project),
            name: Set("Staging".into()),
            slug: Set("staging".into()),
            subdomain: Set(format!("staging-{project}")),
            host: Set(format!("staging-{project}.example.test")),
            upstreams: Set(Default::default()),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .unwrap()
        .id;
        let deployment = self
            .insert_id(&format!(
                "INSERT INTO deployments (project_id, environment_id, created_at, updated_at, \
                 slug, state, metadata) \
                 VALUES ({project}, {environment}, NOW(), NOW(), '{slug}', 'completed', '{{}}') \
                 RETURNING id"
            ))
            .await;
        (project, environment, deployment)
    }
}

/// One instant for the whole test run, some hours ago, on a whole microsecond.
fn origin() -> DateTime<Utc> {
    static ORIGIN: std::sync::OnceLock<DateTime<Utc>> = std::sync::OnceLock::new();
    *ORIGIN.get_or_init(|| {
        DateTime::from_timestamp((Utc::now() - Duration::hours(6)).timestamp(), 0).unwrap()
    })
}

fn log(project_id: i32, at: DateTime<Utc>, body: &str) -> LogRecord {
    LogRecord {
        ingest_identity: None,
        project_id: Some(project_id),
        deployment_id: None,
        workload: None,
        resource: ResourceInfo {
            service_name: "synthetic-api".into(),
            service_version: Some("v1".into()),
            deployment_environment: None,
            attributes: BTreeMap::new(),
        },
        timestamp: at,
        observed_timestamp: at + Duration::milliseconds(3),
        severity: LogSeverity::Info,
        severity_text: "INFO".into(),
        body: body.into(),
        trace_id: None,
        span_id: None,
        attributes: BTreeMap::new(),
        attribute_types: BTreeMap::new(),
    }
}

fn with(mut record: LogRecord, attributes: &[(&str, &str, Option<LogAttributeType>)]) -> LogRecord {
    for (key, value, ty) in attributes {
        record
            .attributes
            .insert((*key).to_string(), (*value).to_string());
        if let Some(ty) = ty {
            record.attribute_types.insert((*key).to_string(), *ty);
        }
    }
    record
}

fn identified(mut record: LogRecord, id: u8) -> LogRecord {
    record.ingest_identity = Some(IngestIdentity::from_digest([id; 32]));
    record
}

fn scoped(project_id: i32) -> LogQuery {
    LogQuery {
        project_id,
        ..Default::default()
    }
}

/// Every field a reader sees. The stores return no ingest identity.
fn shown(record: &LogRecord) -> String {
    format!(
        "{} workload={:?}",
        serde_json::to_string(record).unwrap(),
        record.workload
    )
}

async fn page(storage: &dyn OtelStorage, query: LogQuery) -> Vec<String> {
    storage
        .query_logs(query)
        .await
        .unwrap()
        .iter()
        .map(shown)
        .collect()
}

async fn bodies(storage: &dyn OtelStorage, query: LogQuery) -> Vec<String> {
    storage
        .query_logs(query)
        .await
        .unwrap()
        .into_iter()
        .map(|record| record.body)
        .collect()
}

/// Numbers at the edge of what PostgreSQL's `numeric` holds, and spellings a
/// parser may miss. ClickHouse must read the text the same way.
const EDGE_NUMBERS: [&str; 22] = [
    "1e131071",
    "1e131072",
    "-1e131071",
    "1e-16383",
    "1e-16384",
    "0e999999999",
    "0e1000000000",
    "0e1073741823",
    "0e1073741824",
    "0e9999999999",
    "0e-16384",
    "1e00000000000000000002",
    "1e99999999999999999999",
    "+5",
    "5.",
    ".5",
    "007",
    "-.5e+1",
    "1.2.3",
    " 1",
    "1e",
    "NaN",
];

/// Where two answers part, or `None` when they are the same.
fn difference<T: PartialEq + std::fmt::Debug>(seen: &[T], expected: &[T]) -> Option<String> {
    let at = (0..seen.len().max(expected.len())).find(|n| seen.get(*n) != expected.get(*n))?;
    Some(format!(
        "{} rows instead of {}, first different at {at}:\n  seen     {:?}\n  expected {:?}",
        seen.len(),
        expected.len(),
        seen.get(at),
        expected.get(at)
    ))
}

/// Records that differ in everything a filter or the order looks at.
fn varied_records(
    (project, environment, deployment): (i32, i32, i32),
    (other, other_environment, other_deployment): (i32, i32, i32),
    sandbox: WorkloadRef,
) -> Vec<LogRecord> {
    let t0 = origin();
    let at = |seconds: i64| t0 + Duration::seconds(seconds);
    let mut records = Vec::new();

    // Severities, services, traces, and timestamps finer than a microsecond.
    for (n, severity) in [
        LogSeverity::Trace,
        LogSeverity::Debug,
        LogSeverity::Info,
        LogSeverity::Warn,
        LogSeverity::Error,
        LogSeverity::Fatal,
    ]
    .into_iter()
    .enumerate()
    {
        let mut record = log(
            project,
            at(n as i64) + Duration::nanoseconds(1_234_400 + 100 * n as i64),
            &format!("severity {n}"),
        );
        record.severity = severity;
        record.severity_text = format!("custom-{n}");
        record.trace_id = (n % 2 == 0).then(|| "0af7651916cd43dd8448eb211c80319c".into());
        record.span_id = (n % 3 == 0).then(|| "b7ad6b7169203331".into());
        if n % 2 == 1 {
            record.resource.service_name = "synthetic-worker".into();
            record.resource.service_version = None;
        }
        records.push(record);
    }

    // Text a search treats specially in either database.
    for (n, body) in [
        "100% of requests",
        "100 of requests",
        "snake_case name",
        "snakeXcase name",
        r"C:\temp\new",
        "C:tempnew",
        "it's a 'quoted' one",
        "GRÜSSE an ÉMILE",
        "line one\nline two\ttab",
        "emoji 🦀 crab",
        "",
        "?question {brace} $1",
    ]
    .into_iter()
    .enumerate()
    {
        records.push(log(project, at(20 + n as i64), body));
    }

    // Values that a float or a 64-bit integer would merge.
    use LogAttributeType::{Array, Boolean, Double, Integer, String as Text};
    for (n, (value, ty)) in [
        ("9007199254740993", Some(Integer)),
        ("9007199254740992", Some(Integer)),
        ("-9007199254740993", Some(Integer)),
        ("9007199254740993", Some(Text)),
        ("9007199254740993", None),
        ("0", Some(Integer)),
        ("0.1234567890123456789", Some(Double)),
        ("0.1234567890123456788", Some(Double)),
        ("1.5e3", Some(Double)),
        ("1500", Some(Double)),
        ("-1.5E-3", Some(Double)),
        ("-0.0", Some(Double)),
        ("not a number", Some(Double)),
        ("1e999999999", Some(Double)),
        ("true", Some(Boolean)),
        ("[1,2]", Some(Array)),
        ("", Some(Text)),
    ]
    .into_iter()
    .enumerate()
    {
        records.push(with(
            log(project, at(40 + n as i64), &format!("count {value}")),
            &[("count", value, ty)],
        ));
    }

    for (n, value) in EDGE_NUMBERS.into_iter().enumerate() {
        records.push(with(
            log(project, at(200 + n as i64), &format!("edge {value}")),
            &[("edge", value, Some(Double))],
        ));
    }

    // One timestamp: the SDK's own time and sequence decide, then the order
    // of arrival. A value that is no number sorts as if it were not there.
    let tied = at(70);
    for (n, (time, sequence)) in [
        (Some("1790000000.123456789"), Some("2")),
        (Some("1790000000.123456789"), Some("10")),
        (Some("1790000000.123456788"), Some("99")),
        (Some("1790000000.1234567891"), None),
        (None, Some("7")),
        (None, None),
        (Some("broken"), Some("1")),
        (None, None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut record = log(project, tied, &format!("tied {n}"));
        if let Some(time) = time {
            record = with(record, &[("temps.sentry.timestamp", time, Some(Double))]);
        }
        if let Some(sequence) = sequence {
            record = with(
                record,
                &[("sentry.timestamp.sequence", sequence, Some(Integer))],
            );
        }
        records.push(record);
    }

    // Every way a record belongs to an environment, and ways it does not.
    let own = environment.to_string();
    let foreign = other_environment.to_string();
    let label = |label: &str, second: i64, body: &str| {
        let mut record = log(project, at(second), body);
        record.resource.deployment_environment = Some(label.into());
        record
    };
    let mut deployed = log(project, at(80), "own deployment");
    deployed.deployment_id = Some(deployment);
    let mut foreign_deployment = log(project, at(81), "deployment of the other project");
    foreign_deployment.deployment_id = Some(other_deployment);
    let mut platform = log(project, at(82), "platform record of the environment");
    platform.workload = Some(WorkloadRef::new(
        WorkloadKind::Deployment,
        i64::from(environment),
    ));
    records.extend([
        deployed,
        foreign_deployment,
        platform,
        label("STAGING", 83, "named staging"),
        label("production", 84, "named production"),
        with(
            label("production", 85, "bound by its token"),
            &[(INGEST_ENVIRONMENT_ATTRIBUTE, own.as_str(), Some(Integer))],
        ),
        with(
            label("staging", 86, "bound elsewhere by its token"),
            &[(
                INGEST_ENVIRONMENT_ATTRIBUTE,
                foreign.as_str(),
                Some(Integer),
            )],
        ),
        with(
            label("production", 87, "bound by its DSN"),
            &[(SENTRY_ENVIRONMENT_ATTRIBUTE, own.as_str(), Some(Integer))],
        ),
        with(
            label("staging", 88, "bound elsewhere by its DSN"),
            &[(
                SENTRY_ENVIRONMENT_ATTRIBUTE,
                foreign.as_str(),
                Some(Integer),
            )],
        ),
    ]);

    // The other project says the same things, some at the same instants.
    for n in 0..6 {
        let mut record = log(other, at(n), "severity 2");
        record.trace_id = Some("0af7651916cd43dd8448eb211c80319c".into());
        record.resource.deployment_environment = Some("staging".into());
        records.push(with(record, &[("count", "9007199254740993", None)]));
    }

    // Connections of a sandbox: in the project, in the other, and in none.
    for (n, (owner, host, port, address, outcome, kind, count)) in [
        (
            Some(project),
            "api.example.com",
            "443",
            "192.0.2.1",
            "allowed",
            "https",
            None,
        ),
        (
            Some(project),
            "api.example.com",
            "443",
            "::ffff:192.0.2.1",
            "allowed",
            "https",
            Some("41"),
        ),
        (
            None,
            "api.example.com",
            "443",
            "192.0.2.1",
            "allowed",
            "https",
            Some("0"),
        ),
        (
            None,
            "db.example.com",
            "5432",
            "192.0.2.7",
            "allowed",
            "tcp",
            Some("7"),
        ),
        (
            Some(other),
            "192.0.2.9",
            "80",
            "192.0.2.9",
            "allowed",
            "http",
            None,
        ),
        (
            Some(project),
            "2001:db8::1",
            "80",
            "2001:db8::1",
            "allowed",
            "http",
            Some("x"),
        ),
        (
            Some(project),
            "blocked.example.com",
            "443",
            "",
            "denied",
            "https",
            None,
        ),
        (
            Some(project),
            "relay.example.com",
            "443",
            "192.0.2.3",
            "allowed",
            "relay",
            None,
        ),
        (
            Some(project),
            "Äpi.example.com",
            "443",
            "192.0.2.4",
            "allowed",
            "https",
            None,
        ),
        (
            Some(project),
            "Zpi.example.com",
            "443",
            "192.0.2.5",
            "allowed",
            "https",
            None,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let mut record = log(0, at(100 + n as i64), "connection");
        record.project_id = owner;
        record.workload = Some(sandbox);
        record = with(
            record,
            &[
                ("server.address", host, Some(Text)),
                ("server.port", port, Some(Integer)),
                ("temps.egress.outcome", outcome, Some(Text)),
                ("temps.egress.kind", kind, Some(Text)),
            ],
        );
        if !address.is_empty() {
            record = with(record, &[("network.peer.address", address, Some(Text))]);
        }
        if let Some(count) = count {
            record = with(record, &[("temps.egress.count", count, Some(Integer))]);
        }
        records.push(record);
    }
    // One with no destination at all.
    let mut bare = with(
        log(0, at(120), "connection"),
        &[
            ("temps.egress.outcome", "allowed", Some(Text)),
            ("temps.egress.kind", "tcp", Some(Text)),
        ],
    );
    bare.project_id = None;
    bare.workload = Some(sandbox);
    records.push(bare);
    records
}

fn varied_queries(
    (project, environment, _): (i32, i32, i32),
    (other, other_environment, _): (i32, i32, i32),
    sandbox: WorkloadRef,
) -> Vec<LogQuery> {
    let t0 = origin();
    let mut queries = vec![
        scoped(project),
        scoped(other),
        scoped(0),
        scoped(-1),
        LogQuery {
            environment_id: Some(environment),
            ..scoped(project)
        },
        LogQuery {
            environment_id: Some(other_environment),
            ..scoped(project)
        },
        LogQuery {
            environment_id: Some(i32::MAX),
            ..scoped(project)
        },
        LogQuery {
            workload: Some(sandbox),
            ..scoped(project)
        },
        LogQuery {
            workload: Some(sandbox),
            workload_in_any_project: true,
            ..scoped(0)
        },
        LogQuery {
            workload: Some(WorkloadRef::new(WorkloadKind::Sandbox, sandbox.id + 1)),
            workload_in_any_project: true,
            ..scoped(0)
        },
        // The flag without a workload lifts nothing.
        LogQuery {
            workload_in_any_project: true,
            ..scoped(project)
        },
        LogQuery {
            service_name: Some("synthetic-worker".into()),
            ..scoped(project)
        },
        LogQuery {
            trace_id: Some("0af7651916cd43dd8448eb211c80319c".into()),
            ..scoped(project)
        },
        LogQuery {
            start_time: Some(t0 + Duration::seconds(3)),
            end_time: Some(t0 + Duration::seconds(45)),
            ..scoped(project)
        },
        // A bound on a stored timestamp includes it.
        LogQuery {
            start_time: Some(t0 + Duration::seconds(70)),
            end_time: Some(t0 + Duration::seconds(70)),
            ..scoped(project)
        },
        LogQuery {
            end_time: Some(t0 - Duration::hours(1)),
            ..scoped(project)
        },
        LogQuery {
            severity: Some(LogSeverity::Info),
            service_name: Some("synthetic-api".into()),
            search: Some("severity".into()),
            ..scoped(project)
        },
    ];
    for severity in [
        LogSeverity::Trace,
        LogSeverity::Debug,
        LogSeverity::Warn,
        LogSeverity::Error,
        LogSeverity::Fatal,
    ] {
        queries.push(LogQuery {
            severity: Some(severity),
            ..scoped(project)
        });
    }
    for search in [
        "severity",
        "SEVERITY",
        "100%",
        r"100\%",
        "snake_case",
        r"snake\_case",
        r"C:\temp",
        r"C:\\temp",
        r"\",
        r"\\",
        "'quoted'",
        "' OR '1'='1",
        "grüsse",
        "émile",
        "line two",
        "\n",
        "🦀",
        "a",
        "",
        "%",
        "_",
        "?question {brace} $1",
    ] {
        queries.push(LogQuery {
            search: Some(search.into()),
            ..scoped(project)
        });
    }
    use LogAttributeOperator::{Eq, Gt, Gte, Lt, Lte, Ne};
    use LogAttributeType::{Array, Boolean, Double, Integer, String as Text};
    let mut attribute = |key: &str, ty, operator, value: &str| {
        queries.push(LogQuery {
            attribute_filter: Some(LogAttributeFilter {
                key: key.into(),
                ty,
                operator,
                value: value.into(),
            }),
            ..scoped(project)
        });
    };
    for operator in [Eq, Ne, Lt, Lte, Gt, Gte] {
        for value in ["9007199254740993", "9007199254740992", "0", "-1"] {
            attribute("count", Some(Integer), operator, value);
        }
        for value in ["0.12345678901234567885", "1500.0", "15e2", "0", "-0.0015"] {
            attribute("count", Some(Double), operator, value);
        }
    }
    for value in EDGE_NUMBERS.into_iter().chain(["1e300", "-1e300"]) {
        for operator in [Eq, Lt, Gte] {
            attribute("edge", Some(Double), operator, value);
        }
    }
    for operator in [Eq, Ne] {
        attribute("count", None, operator, "9007199254740993");
        attribute("count", None, operator, "");
        attribute("count", Some(Text), operator, "9007199254740993");
        attribute("count", Some(Text), operator, "");
        attribute("count", Some(Boolean), operator, "true");
        attribute("count", Some(Array), operator, "[1,2]");
        attribute("missing", None, operator, "x");
    }
    attribute("count' OR '1'='1", None, Eq, "9007199254740993");
    // Some edge numbers are refused as a filter value by either store.
    queries.retain(|query| {
        query
            .attribute_filter
            .as_ref()
            .is_none_or(|filter| filter.validate().is_ok())
    });
    queries
}

/// The same records give the same answers from PostgreSQL alone, from
/// ClickHouse alone, and from the two together however they are split.
#[tokio::test]
async fn logs_read_the_same_whichever_store_holds_them() {
    for version in VERSIONS {
        let Some(stores) = Stores::start(version).await else {
            return;
        };
        let project = stores.project("synthetic-one").await;
        let other = stores.project("synthetic-two").await;
        let sandbox = WorkloadRef::new(WorkloadKind::Sandbox, 9);
        let records = varied_records(project, other, sandbox);
        let queries = varied_queries(project, other, sandbox);

        // Which records PostgreSQL holds from before the switch.
        type Split = fn(usize, usize) -> bool;
        let splits: [(&str, Split); 4] = [
            ("all new", |_, _| false),
            ("all old", |_, _| true),
            ("interleaved", |n, _| n % 2 == 0),
            ("older half old", |n, count| n < count / 2),
        ];
        for (name, is_old) in splits {
            let (old, new): (Vec<_>, Vec<_>) = records
                .iter()
                .cloned()
                .enumerate()
                .partition(|(n, _)| is_old(*n, records.len()));
            let values = |part: Vec<(usize, LogRecord)>| -> Vec<LogRecord> {
                part.into_iter().map(|(_, record)| record).collect()
            };
            let (old, new) = (values(old), values(new));

            // PostgreSQL alone, with the records arriving in the same order.
            stores.clear().await;
            stores.postgres.store_logs(old.clone()).await.unwrap();
            stores.postgres.store_logs(new.clone()).await.unwrap();
            let mut expected = Vec::new();
            for query in &queries {
                let whole = LogQuery {
                    limit: Some(1000),
                    ..query.clone()
                };
                expected.push((
                    page(stores.postgres.as_ref(), whole).await,
                    stores.postgres.count_logs(query.clone()).await.unwrap(),
                ));
            }
            let destinations = |limit| LogDestinationQuery {
                workload: sandbox,
                start_time: origin() + Duration::seconds(101),
                limit,
            };
            let expected_destinations = stores
                .postgres
                .log_destinations(destinations(100))
                .await
                .unwrap();
            assert!(expected_destinations.len() > 4);

            // The same with ClickHouse on.
            stores.clear().await;
            stores.postgres.store_logs(old).await.unwrap();
            let storage = stores.clickhouse();
            let stored = storage.store_logs(new.clone()).await.unwrap();
            assert_eq!(stored, new.len() as u64);
            let mut differences = Vec::new();
            for (query, (rows, count)) in queries.iter().zip(&expected) {
                let context = format!("ClickHouse {version}, {name}, {query:?}");
                let whole = LogQuery {
                    limit: Some(1000),
                    ..query.clone()
                };
                let seen = page(&storage, whole).await;
                differences
                    .extend(difference(&seen, rows).map(|found| format!("{context}: {found}")));
                assert_eq!(rows.len() as u64, *count, "{context}");
                let counted = storage.count_logs(query.clone()).await.unwrap();
                if counted != *count {
                    differences.push(format!("{context}: counted {counted}, not {count}"));
                }
            }
            assert!(
                differences.is_empty(),
                "{} differences\n{}",
                differences.len(),
                differences.join("\n")
            );
            // Any page is that slice of the whole.
            let whole = &expected[0].0;
            for limit in [1u64, 7, 50] {
                for offset in (0..whole.len() as u64 + 8).step_by(limit.max(5) as usize) {
                    let query = LogQuery {
                        limit: Some(limit),
                        offset: Some(offset),
                        ..scoped(project.0)
                    };
                    let from = (offset as usize).min(whole.len());
                    let to = (from + limit as usize).min(whole.len());
                    assert_eq!(
                        page(&storage, query).await,
                        whole[from..to],
                        "ClickHouse {version}, {name}, limit {limit} offset {offset}"
                    );
                }
            }
            for limit in [100usize, 3, 1] {
                let seen = storage
                    .log_destinations(destinations(limit as u32))
                    .await
                    .unwrap();
                let expected = &expected_destinations[..limit.min(expected_destinations.len())];
                assert_eq!(
                    seen, expected,
                    "ClickHouse {version}, {name}, limit {limit}"
                );
            }
        }
    }
}

/// A record arrives once however often it is sent, and a failed insert leaves
/// nothing that makes the retry drop it.
#[tokio::test]
async fn a_repeated_log_is_stored_once_and_a_failed_insert_loses_nothing() {
    let Some(stores) = Stores::start("26.2.5").await else {
        return;
    };
    let storage = stores.clickhouse();
    // Unmerged copies stay visible to a read that does not collapse them.
    stores.execute_ch("SYSTEM STOP MERGES log_events").await;
    let at = origin();
    let count = |project| {
        let storage = &storage;
        async move { storage.count_logs(scoped(project)).await.unwrap() }
    };

    // With an identity, each delivery is a different request.
    for _ in 0..3 {
        let sent = identified(log(1, at, "identified"), 1);
        storage.store_logs(vec![sent]).await.unwrap();
    }
    assert_eq!(count(1).await, 1);
    assert_eq!(bodies(&storage, scoped(1)).await, ["identified"]);
    #[derive(::clickhouse::Row, serde::Deserialize)]
    struct Rows {
        rows: u64,
    }
    let raw: Rows = stores
        .config
        .client()
        .query("SELECT count() AS rows FROM log_events")
        .fetch_one()
        .await
        .unwrap();
    assert_eq!(raw.rows, 3, "the reads collapsed copies that are there");

    // Twice in one batch, next to one that only looks the same.
    let batch = vec![
        identified(log(2, at, "same"), 2),
        identified(log(2, at, "same"), 2),
        identified(log(2, at, "same"), 3),
        log(2, at, "same"),
        log(2, at, "same"),
    ];
    storage.store_logs(batch).await.unwrap();
    assert_eq!(count(2).await, 4);

    // Without an identity: attempts to store one delivery are one, and a
    // later delivery of equal records is another.
    let delivery = Uuid::new_v4();
    let anonymous = vec![log(3, at, "first"), log(3, at, "second")];
    for _ in 0..3 {
        storage
            .store_log_delivery(delivery, anonymous.clone())
            .await
            .unwrap();
    }
    assert_eq!(bodies(&storage, scoped(3)).await, ["second", "first"]);
    // A page that ends between copies still has as many records as asked for.
    for (offset, body) in [(0, "second"), (1, "first")] {
        let one = LogQuery {
            limit: Some(1),
            offset: Some(offset),
            ..scoped(3)
        };
        assert_eq!(bodies(&storage, one).await, [body]);
    }
    storage.store_logs(anonymous).await.unwrap();
    assert_eq!(count(3).await, 4);

    // The insert fails: the sender is told, and nothing is kept anywhere.
    stores
        .execute_ch("RENAME TABLE log_events TO log_events_away")
        .await;
    let sent = vec![identified(log(4, at, "retried"), 4)];
    storage.store_logs(sent.clone()).await.unwrap_err();
    for table in ["otel_log_events", "otel_ingest_receipts"] {
        let sql = format!("SELECT count(*)::int AS id FROM {table}");
        assert_eq!(stores.insert_id(&sql).await, 0, "{table}");
    }
    stores
        .execute_ch("RENAME TABLE log_events_away TO log_events")
        .await;
    storage.store_logs(sent).await.unwrap();
    assert_eq!(bodies(&storage, scoped(4)).await, ["retried"]);
}

/// The hour after ClickHouse is turned on: a sender repeats what PostgreSQL
/// stored just before. Its receipt is honoured, only for its own project.
#[tokio::test]
async fn a_log_stored_before_the_switch_is_not_stored_again() {
    let Some(stores) = Stores::start("26.2.5").await else {
        return;
    };
    let at = origin();
    let (own, ..) = stores.project("synthetic-one").await;
    let (other, ..) = stores.project("synthetic-two").await;
    let before = identified(log(own, at, "before"), 1);
    stores
        .postgres
        .store_logs(vec![before.clone(), log(own, at, "anonymous")])
        .await
        .unwrap();
    let storage = stores.clickhouse();
    let after = identified(log(own, at + Duration::seconds(1), "after"), 2);
    let neighbour = identified(log(other, at, "neighbour"), 1);
    let stored = storage
        .store_logs(vec![before.clone(), after, neighbour])
        .await
        .unwrap();
    assert_eq!(stored, 2);
    let seen = bodies(&storage, scoped(own)).await;
    assert_eq!(seen, ["after", "anonymous", "before"]);
    assert_eq!(bodies(&storage, scoped(other)).await, ["neighbour"]);

    // A receipt that expired protects nothing, as in PostgreSQL.
    stores
        .execute_pg("UPDATE otel_ingest_receipts SET expires_at = NOW() - INTERVAL '1 second'")
        .await;
    assert_eq!(storage.store_logs(vec![before]).await.unwrap(), 1);
}

/// Old logs count towards the quota and are readable until retention removes
/// them; from then on PostgreSQL is not read.
#[tokio::test]
async fn old_logs_count_until_retention_removes_them() {
    let Some(stores) = Stores::start("26.2.5").await else {
        return;
    };
    let old: Vec<_> = (0..500)
        .map(|n| log(1, origin() + Duration::seconds(n), &"old ".repeat(200)))
        .collect();
    stores.postgres.store_logs(old).await.unwrap();
    stores.execute_pg("ANALYZE otel_log_events").await;
    let storage = stores.clickhouse();
    let bytes = |project| {
        let storage = &storage;
        async move {
            storage
                .get_storage_quota(project)
                .await
                .unwrap()
                .total_bytes
        }
    };
    let only_old = bytes(1).await;
    assert!(only_old > 0);
    let new: Vec<_> = (0..500)
        .map(|n| log(1, Utc::now(), &format!("{n} {}", Uuid::new_v4())))
        .collect();
    storage.store_logs(new).await.unwrap();
    assert!(bytes(1).await > only_old);
    assert_eq!(storage.count_logs(scoped(1)).await.unwrap(), 1000);

    // Retention drops whole chunks; the running process notices once its
    // cached range is stale, a new one at once.
    stores.execute_pg("DELETE FROM otel_log_events").await;
    let restarted = stores.clickhouse();
    assert_eq!(restarted.count_logs(scoped(1)).await.unwrap(), 500);
    // A row nobody could have written: seeing it would be a read.
    stores
        .postgres
        .store_logs(vec![log(1, origin(), "unread")])
        .await
        .unwrap();
    assert_eq!(restarted.count_logs(scoped(1)).await.unwrap(), 500);
}

/// Before its migration has run there is no `log_events`. The quota still counts
/// everything else, and reads of logs say "try again", not that they are broken.
#[tokio::test]
async fn a_missing_log_table_hides_no_usage_and_is_not_a_server_error() {
    let Some(stores) = Stores::start("26.2.5").await else {
        return;
    };
    stores
        .postgres
        .store_logs(vec![log(1, origin(), "old")])
        .await
        .unwrap();
    let points: Vec<_> = (0..200)
        .map(|n| {
            let mut point = temps_otel::types::MetricPoint::skeleton(
                1,
                None,
                ResourceInfo::default(),
                format!("synthetic.metric.{n}"),
                temps_otel::types::MetricType::Gauge,
                "1".into(),
                Utc::now(),
                BTreeMap::new(),
            );
            point.value = Some(f64::from(n));
            point
        })
        .collect();
    stores.clickhouse().store_metrics(points).await.unwrap();
    stores.execute_pg("ANALYZE otel_log_events").await;
    let bytes = |storage: ClickHouseOtelStorage| async move {
        storage.get_storage_quota(1).await.unwrap().total_bytes
    };
    let used = bytes(stores.clickhouse()).await;
    assert!(used > 0);

    // Every start holds writes for a moment, also when nothing is missing.
    let storage = stores.clickhouse();
    let hold = storage.hold_writes_until_migrated();
    assert_eq!(bytes(storage).await, used);
    drop(hold);

    stores.execute_ch("DROP TABLE log_events SYNC").await;
    let storage = stores.clickhouse();
    let hold = storage.hold_writes_until_migrated();
    assert_eq!(bytes(storage).await, used);
    drop(hold);

    let storage = stores.clickhouse();
    let _hold = storage.hold_writes_until_migrated();
    let from = origin() - Duration::days(1);
    let destinations = LogDestinationQuery {
        workload: WorkloadRef::new(WorkloadKind::Sandbox, 9),
        start_time: from,
        limit: 10,
    };
    let releases = ReleaseSignalQuery {
        project_id: 1,
        release: None,
        start_time: from,
        end_time: Utc::now(),
    };
    for (read, error) in [
        ("logs", storage.query_logs(scoped(1)).await.err()),
        ("count", storage.count_logs(scoped(1)).await.err()),
        (
            "destinations",
            storage.log_destinations(destinations).await.err(),
        ),
        ("releases", storage.release_signals(releases).await.err()),
    ] {
        let error = error.unwrap_or_else(|| panic!("{read}: answered without its table"));
        assert!(error.is_unavailable(), "{read}: {error:?}");
    }
}
