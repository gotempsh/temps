// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The feed returns exactly what the query it replaced returned.
//!
//! [`reference`] is that query, kept word for word: it merged every source,
//! computed the normalised status of every row in the window and filtered,
//! counted and paginated the result. It is slow and obviously right, so it
//! is the specification the per-slice query is compared with, over every
//! source, state, scope, filter and page.

use super::*;
use sea_orm::ConnectionTrait;
use temps_test_utils::TestDatabase;

/// The replaced query. Do not "improve" it.
mod reference {
    use super::super::*;

    const SELECT_COLUMNS: &str = "op_id, kind, status, raw_state, project_id, project_slug, \
     environment_id, environment_name, deployment_id, service_id, service_name, backup_id, \
     backup_uuid, s3_source_id, restore_run_id, agent_run_id, phase, mode, target_service_name, \
     failure_reason, created_at, started_at, finished_at, triggered_by_user_id, \
     related_deployment_id, branch_ref, commit_sha";

    pub struct ReferenceQuery {
        pub page_sql: String,
        pub page_values: Vec<Value>,
        pub count_sql: String,
        pub count_values: Vec<Value>,
    }

    /// Build the page and count statements.
    pub fn build(
        query: &OperationsQuery,
        scope: &OperationsScope,
        access: OperationSourceAccess,
        window_start: DateTime<Utc>,
    ) -> Result<Option<ReferenceQuery>, OperationsError> {
        let offset = query.offset()?;
        let sources = included_sources(query.kind, access);
        if sources.is_empty() {
            return Ok(None);
        }

        let mut params = Params { values: Vec::new() };
        let window = params.push(window_start);

        let hidden_list = match scope {
            OperationsScope::Projects { hidden_project_ids } if !hidden_project_ids.is_empty() => {
                Some(
                    hidden_project_ids
                        .iter()
                        .map(|id| params.push(*id))
                        .collect::<Vec<_>>()
                        .join(", "),
                )
            }
            _ => None,
        };
        let scope_project = match scope {
            OperationsScope::SingleProject { project_id } => Some(params.push(*project_id)),
            _ => None,
        };
        let filter_project = query.project_id.map(|id| params.push(id));
        let filter_kind = query.kind.map(|kind| params.push(kind.as_str()));

        let filters = ProjectFilters {
            scope,
            hidden_list: hidden_list.as_deref(),
            scope_project: scope_project.as_deref(),
            filter_project: filter_project.as_deref(),
        };

        let branches: Vec<String> = sources
            .iter()
            .map(|source| match source {
                OperationSource::Deployments => deployments_branch(&window, &filters),
                OperationSource::RestoreRuns => restore_branch(&window, &filters),
                OperationSource::Backups => backups_branch(&window, &filters),
                OperationSource::AutofixRuns => autofix_branch(&window, &filters),
            })
            .collect();

        let kind_filter = match &filter_kind {
            Some(placeholder) => format!(" WHERE u.kind = {placeholder}"),
            None => String::new(),
        };
        let cte = format!(
            "WITH ops AS (SELECT * FROM ({}) u{kind_filter})",
            branches.join(" UNION ALL ")
        );

        let status_filter = match query.status {
            OperationStatusFilter::All => "TRUE".to_string(),
            OperationStatusFilter::Running => {
                format!("status IN ({})", statuses_sql(OperationStatus::is_active))
            }
            OperationStatusFilter::Waiting => "status = 'waiting'".to_string(),
            OperationStatusFilter::Finished => {
                format!("status IN ({})", statuses_sql(OperationStatus::is_finished))
            }
        };

        let count_sql = format!(
            "{cte} SELECT COUNT(*) FILTER (WHERE {status_filter}) AS total, \
             COUNT(*) FILTER (WHERE status IN ({})) AS running_count FROM ops",
            statuses_sql(OperationStatus::is_active)
        );
        let count_values = params.values.clone();

        let limit =
            params.push(i64::try_from(query.page_size).unwrap_or(OPERATIONS_MAX_PAGE_SIZE as i64));
        let offset = params.push(offset);
        let page_sql = format!(
            "{cte} SELECT {SELECT_COLUMNS} FROM ops WHERE {status_filter} \
             ORDER BY created_at DESC, op_id DESC LIMIT {limit} OFFSET {offset}"
        );

        Ok(Some(ReferenceQuery {
            page_sql,
            page_values: params.values,
            count_sql,
            count_values,
        }))
    }

    fn statuses_sql(predicate: fn(OperationStatus) -> bool) -> String {
        ALL_STATUSES
            .iter()
            .filter(|status| predicate(**status))
            .map(|status| format!("'{}'", status.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn where_clause(base: Vec<String>, extra: Vec<String>) -> String {
        let all: Vec<String> = base.into_iter().chain(extra).collect();
        format!("WHERE {}", all.join(" AND "))
    }

    fn deployments_branch(window: &str, filters: &ProjectFilters<'_>) -> String {
        let status = DEPLOYMENT_STATES.case_sql("d.state");
        let related = format!(
            "COALESCE({}, {})",
            json_int("d.metadata->>'rolledBackFromId'"),
            json_int("d.context_vars->>'source_deployment_id'")
        );
        let failure =
            format!("CASE WHEN ({status}) IN ('failed', 'cancelled') THEN d.cancelled_reason END");
        let base = vec![format!(
            "(d.created_at >= {window} OR d.state IN ({}))",
            DEPLOYMENT_STATES.states_sql(|status| !status.is_finished())
        )];
        format!(
            "SELECT 'deployment:' || d.id::text AS op_id, {DEPLOYMENT_KIND_SQL} AS kind, \
             {status} AS status, d.state AS raw_state, d.project_id AS project_id, \
             p.slug AS project_slug, d.environment_id AS environment_id, \
             e.name AS environment_name, d.id AS deployment_id, NULL::int AS service_id, \
             NULL::text AS service_name, NULL::int AS backup_id, NULL::text AS backup_uuid, \
             NULL::int AS s3_source_id, NULL::int AS restore_run_id, NULL::int AS agent_run_id, \
             NULL::text AS phase, NULL::text AS mode, NULL::text AS target_service_name, \
             {failure} AS failure_reason, d.created_at AS created_at, d.started_at AS started_at, \
             d.finished_at AS finished_at, NULL::int AS triggered_by_user_id, \
             CASE WHEN d.promoted_from_deployment_id IS NOT NULL \
               THEN d.promoted_from_deployment_id ELSE {related} END AS related_deployment_id, \
             d.branch_ref AS branch_ref, d.commit_sha AS commit_sha \
             FROM deployments d \
             JOIN projects p ON p.id = d.project_id AND p.is_deleted = false \
             LEFT JOIN environments e ON e.id = d.environment_id \
             {}",
            where_clause(base, filters.direct("d.project_id"))
        )
    }

    fn restore_branch(window: &str, filters: &ProjectFilters<'_>) -> String {
        let status = RESTORE_STATES.case_sql("r.status");
        let base = vec![format!(
            "(r.created_at >= {window} OR r.status IN ({}))",
            RESTORE_STATES.states_sql(|status| !status.is_finished())
        )];
        format!(
            "SELECT 'restore:' || r.id::text AS op_id, 'restore' AS kind, {status} AS status, \
             r.status AS raw_state, p.id AS project_id, p.slug AS project_slug, \
             NULL::int AS environment_id, NULL::text AS environment_name, NULL::int AS deployment_id, \
             r.source_service_id AS service_id, es.name AS service_name, \
             r.source_backup_id AS backup_id, NULL::text AS backup_uuid, NULL::int AS s3_source_id, \
             r.id AS restore_run_id, NULL::int AS agent_run_id, r.phase AS phase, r.mode AS mode, \
             r.target_service_name AS target_service_name, \
             CASE WHEN ({status}) IN ('failed', 'cancelled') THEN r.error_message END AS failure_reason, \
             r.created_at AS created_at, r.started_at AS started_at, r.finished_at AS finished_at, \
             NULLIF(r.created_by, 0) AS triggered_by_user_id, NULL::int AS related_deployment_id, \
             NULL::text AS branch_ref, NULL::text AS commit_sha \
             FROM restore_runs r \
             LEFT JOIN external_services es ON es.id = r.source_service_id \
             {} {}",
            sole_project_join("r.source_service_id"),
            where_clause(base, restore_visibility(filters))
        )
    }

    fn backups_branch(window: &str, filters: &ProjectFilters<'_>) -> String {
        let status = BACKUP_STATES.case_sql("b.state");
        let base = vec![format!(
            "(b.started_at >= {window} OR b.state IN ({}))",
            BACKUP_STATES.states_sql(|status| !status.is_finished())
        )];
        format!(
            "SELECT 'backup:' || b.id::text AS op_id, 'backup' AS kind, {status} AS status, \
             b.state AS raw_state, p.id AS project_id, p.slug AS project_slug, \
             NULL::int AS environment_id, NULL::text AS environment_name, NULL::int AS deployment_id, \
             esb.service_id AS service_id, COALESCE(es.name, esb.service_name_snapshot) AS service_name, \
             b.id AS backup_id, b.backup_id AS backup_uuid, b.s3_source_id AS s3_source_id, \
             NULL::int AS restore_run_id, NULL::int AS agent_run_id, NULL::text AS phase, \
             NULL::text AS mode, NULL::text AS target_service_name, \
             CASE WHEN ({status}) IN ('failed', 'cancelled') THEN b.error_message END AS failure_reason, \
             b.started_at AS created_at, b.started_at AS started_at, b.finished_at AS finished_at, \
             NULLIF(b.created_by, 0) AS triggered_by_user_id, NULL::int AS related_deployment_id, \
             NULL::text AS branch_ref, NULL::text AS commit_sha \
             FROM backups b \
             LEFT JOIN LATERAL (SELECT x.service_id, x.service_name_snapshot \
               FROM external_service_backups x WHERE x.backup_id = b.id ORDER BY x.id LIMIT 1) esb ON true \
             LEFT JOIN external_services es ON es.id = esb.service_id \
             {} {}",
            sole_project_join("esb.service_id"),
            where_clause(base, backup_visibility(filters))
        )
    }

    fn autofix_branch(window: &str, filters: &ProjectFilters<'_>) -> String {
        let status = AUTOFIX_STATES.case_sql("ar.status");
        let base = vec![
            "ar.trigger_type = 'autofixer'".to_string(),
            format!(
                "(ar.created_at >= {window} OR ar.status IN ({}))",
                AUTOFIX_STATES.states_sql(|status| !status.is_finished())
            ),
        ];
        format!(
            "SELECT 'autofix:' || ar.id::text AS op_id, 'autofix' AS kind, {status} AS status, \
             ar.status AS raw_state, ar.project_id AS project_id, p.slug AS project_slug, \
             NULL::int AS environment_id, NULL::text AS environment_name, \
             ar.preview_deployment_id AS deployment_id, NULL::int AS service_id, \
             NULL::text AS service_name, NULL::int AS backup_id, NULL::text AS backup_uuid, \
             NULL::int AS s3_source_id, NULL::int AS restore_run_id, ar.id AS agent_run_id, \
             ar.phase AS phase, NULL::text AS mode, NULL::text AS target_service_name, \
             CASE WHEN ({status}) IN ('failed', 'cancelled') THEN ar.error_message END AS failure_reason, \
             ar.created_at AS created_at, ar.started_at AS started_at, ar.completed_at AS finished_at, \
             ar.triggered_by_user_id AS triggered_by_user_id, NULL::int AS related_deployment_id, \
             NULL::text AS branch_ref, NULL::text AS commit_sha \
             FROM agent_runs ar \
             JOIN projects p ON p.id = ar.project_id AND p.is_deleted = false \
             {}",
            where_clause(base, filters.direct("ar.project_id"))
        )
    }
}

pub(super) fn all_access() -> OperationSourceAccess {
    OperationSourceAccess {
        deployments: true,
        backups: true,
        autofix: true,
    }
}

/// A migrated database, or `None` (with a message) when Docker is missing.
pub(super) async fn test_database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(database) => Some(database),
        Err(error)
            if temps_test_utils::is_container_runtime_unavailable(&error.to_string())
                || error
                    .to_string()
                    .contains("failed to initialize a docker client") =>
        {
            println!("Docker not available, skipping");
            None
        }
        Err(error) => panic!("failed to create migrated test database: {error}"),
    }
}

pub(super) fn statement(sql: &str, values: Vec<Value>) -> Statement {
    Statement::from_sql_and_values(DatabaseBackend::Postgres, sql, values)
}

const VISIBLE: i32 = 901;
const OTHER_VISIBLE: i32 = 902;
const HIDDEN: i32 = 903;
const DELETED: i32 = 904;

/// The start of the window every query in these tests uses. A whole second,
/// so the seeded rows one microsecond to either side are exact.
fn window_start() -> DateTime<Utc> {
    DateTime::from_timestamp(1_790_000_000, 0).expect("a valid timestamp")
}

/// Every state of a source, known and unknown, as a SQL array.
fn states_array(states: &StateMap, unknown: bool) -> String {
    let mut all: Vec<&str> = states.entries.iter().map(|(state, _)| *state).collect();
    if unknown {
        all.push("mystery");
    }
    format!("ARRAY['{}']", all.join("','"))
}

/// Every source, in every state, in every project, at every interesting age.
///
/// The ages are few and shared, so most rows tie on `created_at` with rows
/// of their own source and of the other sources: inside the window, exactly
/// on its start, one microsecond to either side of it, and long before it.
async fn seed(db: &DatabaseConnection) {
    let ages = "(VALUES ($1::timestamptz + interval '3 days'), ($1 + interval '1 day'), \
         ($1 + interval '1 microsecond'), ($1), ($1 - interval '1 microsecond'), \
         ($1 - interval '60 days')) AS ages(at)";
    let deployment_states = states_array(&DEPLOYMENT_STATES, true);
    let restore_states = states_array(&RESTORE_STATES, false);
    let backup_states = states_array(&BACKUP_STATES, true);
    let autofix_states = states_array(&AUTOFIX_STATES, true);
    for sql in [
        "INSERT INTO users (id, name, email, email_verified, must_change_password, mfa_enabled, \
             created_at, updated_at) \
         SELECT 901, 'Operator', 'operator@example.test', true, false, false, $1, $1"
            .to_string(),
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
             preset, is_deleted, created_at, updated_at) \
         SELECT id, slug, slug, 'repo', 'owner', '.', 'main', 'nixpacks', id = 904, $1, $1 \
         FROM (VALUES (901, 'visible'), (902, 'other-visible'), (903, 'hidden'), (904, 'deleted')) \
             AS p(id, slug)"
            .to_string(),
        "INSERT INTO environments (id, name, slug, subdomain, host, upstreams, created_at, \
             updated_at, project_id) \
         SELECT id, 'env-' || id, 'env-' || id, 'env-' || id, 'env-' || id || '.example.test', \
             '[]', $1, $1, id \
         FROM generate_series(901, 904) id"
            .to_string(),
        // `metadata`, `context_vars` and `promoted_from_deployment_id` vary
        // through every way a row becomes a rollback, a promotion or neither.
        // They follow a hash of the row number, not the number itself, which
        // would tie each kind to some of the ages.
        format!(
            "INSERT INTO deployments (project_id, environment_id, slug, state, metadata, \
                 context_vars, promoted_from_deployment_id, cancelled_reason, branch_ref, \
                 commit_sha, created_at, updated_at, started_at) \
             SELECT project, project, 'deployment-' || n, state, \
                 CASE n % 6 WHEN 0 THEN '{{\"isRollback\": true, \"rolledBackFromId\": 41}}' \
                     WHEN 1 THEN '{{\"isRollback\": false}}' \
                     WHEN 2 THEN '{{\"rolledBackFromId\": \"not a number\"}}' ELSE '{{}}' END::json, \
                 CASE n % 5 WHEN 0 THEN '{{\"trigger\": \"rollback\", \"source_deployment_id\": 42}}' \
                     WHEN 1 THEN '{{\"trigger\": \"user\"}}' WHEN 2 THEN NULL ELSE '{{}}' END::json, \
                 CASE WHEN n % 4 = 0 THEN 43 END, CASE WHEN n % 3 = 0 THEN 'reason' END, \
                 CASE WHEN n % 2 = 0 THEN 'main' END, md5(n::text), at, at, at \
             FROM (SELECT abs(hashint4((row_number() OVER ())::int)) AS n, project, state, at \
                 FROM generate_series(901, 904) project, unnest({deployment_states}) state, {ages}) s"
        ),
        // 901 visible; 902 visible and hidden; 903 hidden; 904 linked to
        // nothing; 905 two visible projects; 906 the deleted project;
        // 907 the deleted and the visible project.
        "INSERT INTO external_services (id, name, service_type, status, created_at, updated_at) \
         SELECT id, 'service-' || id, 'postgres', 'running', $1, $1 \
         FROM generate_series(901, 907) id"
            .to_string(),
        "INSERT INTO project_services (project_id, service_id, created_at, updated_at) \
         SELECT project, service, $1, $1 \
         FROM (VALUES (901, 901), (901, 902), (903, 902), (903, 903), (901, 905), (902, 905), \
             (904, 906), (904, 907), (901, 907)) AS links(project, service)"
            .to_string(),
        "INSERT INTO s3_sources (id, name, bucket_name, bucket_path, region, access_key_id, \
             secret_key, created_at, updated_at) \
         SELECT 901, 'primary', 'bucket', '/', 'us-east-1', 'k', 's', $1, $1"
            .to_string(),
        // `name` records the producers: none, each service alone, and the
        // visible and hidden services together in both orders.
        format!(
            "INSERT INTO backups (name, backup_id, backup_type, state, started_at, s3_source_id, \
                 s3_location, error_message, metadata, compression_type, created_by, tags) \
             SELECT producers, 'uuid-' || row_number() OVER (), 'full', state, at, 901, \
                 's3://bucket/x', 'reason', '{{}}', 'gzip', 901, '[]' \
             FROM unnest(ARRAY['', '901', '902', '903', '904', '905', '906', '907', '901,903', \
                 '903,901']) producers, unnest({backup_states}) state, {ages}"
        ),
        "INSERT INTO external_service_backups (service_id, backup_id, backup_type, state, \
             started_at, s3_location, metadata, compression_type, created_by) \
         SELECT service::int, b.id, 'full', b.state, $1, 's3://bucket/x', '{}', 'gzip', 901 \
         FROM backups b, unnest(string_to_array(b.name, ',')) WITH ORDINALITY AS p(service, n) \
         WHERE b.name <> '' ORDER BY b.id, n"
            .to_string(),
        // One restore per source service, backup producers, target and age.
        format!(
            "INSERT INTO restore_runs (source_backup_id, source_service_id, target_service_id, \
                 mode, status, phase, parameter_overrides, log_id, attempt, error_message, \
                 created_by, created_at, updated_at) \
             SELECT b.id, source, target, 'new_service', \
                 ({restore_states})[1 + abs(hashint4((row_number() OVER ())::int)) % 6], 'restore', '{{}}', 'log', 1, \
                 'reason', 901, at, at \
             FROM (SELECT MIN(id) AS id FROM backups GROUP BY name UNION ALL SELECT NULL) b, \
                 unnest(ARRAY[901, 903, 905]) source, \
                 unnest(ARRAY[NULL, 901, 903, 904]) target, {ages}"
        ),
        format!(
            "INSERT INTO agent_runs (project_id, trigger_type, status, error_message, created_at) \
             SELECT project, trigger, state, 'reason', at \
             FROM generate_series(901, 904) project, unnest(ARRAY['autofixer', 'schedule']) trigger, \
                 unnest({autofix_states}) state, {ages}"
        ),
    ] {
        db.execute(statement(&sql, vec![window_start().into()]))
            .await
            .unwrap_or_else(|error| panic!("seed statement failed: {error}\n{sql}"));
    }
}

/// Runs the replaced query exactly as the service used to.
async fn reference_page(
    db: &DatabaseConnection,
    query: &OperationsQuery,
    scope: &OperationsScope,
    access: OperationSourceAccess,
) -> OperationsPage {
    let Some(built) = reference::build(query, scope, access, window_start()).expect("builds")
    else {
        return OperationsPage {
            operations: Vec::new(),
            total: 0,
            running_count: 0,
        };
    };
    let counts = CountRow::find_by_statement(statement(&built.count_sql, built.count_values))
        .one(db)
        .await
        .expect("reference count")
        .expect("a count row");
    let operations = OperationRow::find_by_statement(statement(&built.page_sql, built.page_values))
        .all(db)
        .await
        .expect("reference page")
        .into_iter()
        .map(|row| row.into_entry().expect("valid row"))
        .collect();
    OperationsPage {
        operations,
        total: counts.total as u64,
        running_count: counts.running_count as u64,
    }
}

const STATUSES: [OperationStatusFilter; 4] = [
    OperationStatusFilter::Running,
    OperationStatusFilter::Waiting,
    OperationStatusFilter::Finished,
    OperationStatusFilter::All,
];

fn kinds() -> Vec<Option<OperationKind>> {
    vec![
        None,
        Some(OperationKind::Deployment),
        Some(OperationKind::Rollback),
        Some(OperationKind::Promotion),
        Some(OperationKind::Restore),
        Some(OperationKind::Backup),
        Some(OperationKind::Autofix),
    ]
}

fn scopes() -> Vec<OperationsScope> {
    let hidden = |ids: &[i32]| OperationsScope::Projects {
        hidden_project_ids: ids.to_vec(),
    };
    vec![
        OperationsScope::Instance,
        hidden(&[]),
        hidden(&[HIDDEN]),
        hidden(&[VISIBLE, HIDDEN]),
        OperationsScope::SingleProject {
            project_id: VISIBLE,
        },
        OperationsScope::SingleProject { project_id: HIDDEN },
        OperationsScope::SingleProject {
            project_id: DELETED,
        },
    ]
}

/// Compares one request with the replaced query and returns what it found.
async fn assert_same(
    service: &OperationsService,
    query: &OperationsQuery,
    scope: &OperationsScope,
    access: OperationSourceAccess,
) -> OperationsPage {
    let expected = reference_page(&service.db, query, scope, access).await;
    let actual = service
        .list_operations_since(query, scope, access, window_start())
        .await
        .expect("list operations");
    let request = format!("{query:?} {scope:?} {access:?}");
    assert_eq!(actual.total, expected.total, "total of {request}");
    assert_eq!(
        actual.running_count, expected.running_count,
        "running_count of {request}"
    );
    assert_eq!(actual.operations, expected.operations, "page of {request}");
    actual
}

/// Every status, kind and project filter for every kind of viewer: same
/// counts, and the same first, second, last and past-the-end pages.
#[tokio::test]
async fn every_filter_scope_and_page_matches_the_replaced_query() {
    let Some(test_db) = test_database().await else {
        return;
    };
    seed(&test_db.db).await;
    let service = OperationsService::new(test_db.db.clone());

    let service = Arc::new(service);
    let mut viewers = tokio::task::JoinSet::new();
    for scope in scopes() {
        let service = service.clone();
        viewers.spawn(async move { compare_every_filter(&service, scope).await });
    }
    let compared = viewers.join_all().await;
    let requests: usize = compared.iter().map(|(requests, _)| requests).sum();
    let empty: usize = compared.iter().map(|(_, empty)| empty).sum();
    assert_eq!(requests, 7 * 4 * 7 * 4);
    assert!(
        empty < requests * 2 / 3,
        "most requests must list something, or this compares nothing: {empty} of {requests} empty"
    );
}

/// Every filter for one viewer. Returns how many it compared and how many of
/// those were empty.
async fn compare_every_filter(
    service: &OperationsService,
    scope: OperationsScope,
) -> (usize, usize) {
    let (mut compared, mut empty) = (0, 0);
    for status in STATUSES {
        for kind in kinds() {
            for project in [None, Some(VISIBLE), Some(HIDDEN), Some(DELETED)] {
                let query = |page| {
                    OperationsQuery::normalize(Some(page), Some(7), Some(status), kind, project)
                };
                let first = assert_same(service, &query(1), &scope, all_access()).await;
                compared += 1;
                if first.total == 0 {
                    empty += 1;
                    continue;
                }
                let last = first.total.div_ceil(7);
                for page in [2, last, last + 1] {
                    assert_same(service, &query(page), &scope, all_access()).await;
                }
            }
        }
    }
    (compared, empty)
}

/// Walking every page yields every row once, in the replaced query's order,
/// although most rows tie on `created_at`.
#[tokio::test]
async fn walking_every_page_keeps_the_order_of_tied_rows() {
    let Some(test_db) = test_database().await else {
        return;
    };
    seed(&test_db.db).await;
    let service = OperationsService::new(test_db.db.clone());
    for status in STATUSES {
        let mut walked: Vec<OperationEntry> = Vec::new();
        let mut page = 1;
        loop {
            let query = OperationsQuery::normalize(Some(page), Some(100), Some(status), None, None);
            let found = assert_same(&service, &query, &OperationsScope::Instance, all_access());
            let found = found.await;
            if found.operations.is_empty() {
                assert_eq!(walked.len() as u64, found.total, "{status:?}");
                break;
            }
            walked.extend(found.operations);
            page += 1;
        }
        let times: std::collections::HashSet<_> = walked.iter().map(|op| op.created_at).collect();
        assert!(times.len() * 4 < walked.len(), "{status:?} must have ties");
        let ids: std::collections::HashSet<_> = walked.iter().map(|op| &op.id).collect();
        assert_eq!(ids.len(), walked.len(), "{status:?} lists a row twice");
    }
}

/// The window includes its first instant and nothing finished before it,
/// while unfinished work has no age limit.
#[tokio::test]
async fn the_window_start_is_inclusive_and_only_limits_finished_work() {
    let Some(test_db) = test_database().await else {
        return;
    };
    seed(&test_db.db).await;
    let service = OperationsService::new(test_db.db.clone());
    for kind in kinds().into_iter().flatten() {
        let mut oldest_finished = None;
        let mut oldest_running = None;
        for (status, oldest) in [
            (OperationStatusFilter::Finished, &mut oldest_finished),
            (OperationStatusFilter::Running, &mut oldest_running),
        ] {
            let query = |page| {
                OperationsQuery::normalize(Some(page), Some(1), Some(status), Some(kind), None)
            };
            let scope = OperationsScope::Instance;
            let first = assert_same(&service, &query(1), &scope, all_access()).await;
            let last = assert_same(&service, &query(first.total), &scope, all_access()).await;
            *oldest = last.operations.first().map(|op| op.created_at);
        }
        assert_eq!(oldest_finished, Some(window_start()), "{kind:?}");
        assert_eq!(
            oldest_running,
            Some(window_start() - Duration::days(60)),
            "{kind:?}"
        );
    }
}

/// A source the caller holds no permission for stays out, and a hidden
/// project's rows never reach someone who cannot see it, whatever they ask.
#[tokio::test]
async fn permissions_and_hidden_projects_match_the_replaced_query() {
    let Some(test_db) = test_database().await else {
        return;
    };
    seed(&test_db.db).await;
    let service = OperationsService::new(test_db.db.clone());
    let scope = OperationsScope::Projects {
        hidden_project_ids: vec![HIDDEN],
    };
    for bits in 0..8_u8 {
        let access = OperationSourceAccess {
            deployments: bits & 1 != 0,
            backups: bits & 2 != 0,
            autofix: bits & 4 != 0,
        };
        for status in STATUSES {
            for kind in kinds() {
                let query = OperationsQuery::normalize(None, Some(100), Some(status), kind, None);
                let page = assert_same(&service, &query, &scope, access).await;
                for op in &page.operations {
                    let allowed = match op.kind.source() {
                        OperationSource::Deployments => access.deployments,
                        OperationSource::RestoreRuns | OperationSource::Backups => access.backups,
                        OperationSource::AutofixRuns => access.autofix,
                    };
                    assert!(allowed, "{access:?} must not list {}", op.id);
                    assert!(
                        !matches!(op.project_id, Some(HIDDEN | DELETED)),
                        "{} belongs to a project the caller cannot see",
                        op.id
                    );
                    assert!(
                        !matches!(op.service_id, Some(902 | 903 | 904 | 906)),
                        "{} acts on a service the caller cannot see",
                        op.id
                    );
                }
            }
        }
    }
    // Asking for the hidden project by id finds nothing either.
    for status in STATUSES {
        let query = OperationsQuery::normalize(None, None, Some(status), None, Some(HIDDEN));
        let page = assert_same(&service, &query, &scope, all_access()).await;
        assert_eq!((page.total, page.running_count), (0, 0), "{status:?}");
    }
    let query = OperationsQuery::normalize(None, None, None, None, Some(OTHER_VISIBLE));
    let page = assert_same(&service, &query, &scope, all_access()).await;
    assert!(page.total > 0, "the neighbouring project is still listed");
}
