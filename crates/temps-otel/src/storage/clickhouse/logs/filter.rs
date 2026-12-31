// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The `WHERE` clause of a log read, with the meaning the PostgreSQL store
//! gives the same query (`log_filter` in `storage/timescaledb.rs`).

use super::numeric;
use crate::ingest::decode::{INGEST_ENVIRONMENT_ATTRIBUTE, SENTRY_ENVIRONMENT_ATTRIBUTE};
use crate::log_attributes::{LogAttributeFilter, LogAttributeType};
use crate::storage::clickhouse::ChBind;
use crate::storage::timescaledb::EnvironmentSpanScope;
use crate::storage::StorageResult;
use crate::types::LogQuery;

/// What selects one environment's logs, resolved from PostgreSQL.
#[derive(Debug, Clone, Default)]
pub(super) struct EnvironmentLogScope {
    pub environment_id: i32,
    /// The environment's project, or `None` when there is no such environment.
    pub project_id: Option<i32>,
    pub spans: EnvironmentSpanScope,
}

#[derive(Debug, Clone)]
pub(super) struct LogFilterSql {
    pub sql: String,
    pub binds: Vec<ChBind>,
    /// Every row of one project in the time range matches.
    pub matches_whole_range: bool,
}

/// `None` when the query can match nothing: it names a project id no project
/// can have, which must not reach the rows stored under 0 for "no project".
pub(super) fn log_filter(
    query: &LogQuery,
    environment: Option<&EnvironmentLogScope>,
) -> StorageResult<Option<LogFilterSql>> {
    if let Some(filter) = &query.attribute_filter {
        filter.validate()?;
    }
    let mut parts: Vec<String> = Vec::new();
    let mut binds: Vec<ChBind> = Vec::new();

    // Only a caller that authorized the workload itself reads its records in
    // any project. Everything else is read within the project.
    let any_project = query.workload.is_some() && query.workload_in_any_project;
    if !any_project {
        if query.project_id <= 0 {
            return Ok(None);
        }
        parts.push("project_id = ?".into());
        binds.push(ChBind::I32(query.project_id));
    }
    if let Some(workload) = query.workload {
        parts.push("workload_kind = ? AND workload_id = ?".into());
        binds.push(ChBind::Str(workload.kind.as_str().to_string()));
        binds.push(ChBind::I64(workload.id));
    }
    if let Some(scope) = environment {
        push_environment(scope, &mut parts, &mut binds);
    }
    if let Some(severity) = query.severity {
        parts.push("severity = ?".into());
        binds.push(ChBind::Str(severity.to_string()));
    }
    if let Some(service) = &query.service_name {
        parts.push("service_name = ?".into());
        binds.push(ChBind::Str(service.clone()));
    }
    if let Some(search) = &query.search {
        // The expression idx_body indexes, so a search of three characters
        // or more skips the granules that cannot hold it.
        parts.push("lowerUTF8(body) LIKE lowerUTF8(?)".into());
        binds.push(ChBind::Str(like_pattern(search)));
    }
    if let Some(trace_id) = &query.trace_id {
        parts.push("trace_id = ?".into());
        binds.push(ChBind::Str(trace_id.clone()));
    }
    if let Some(filter) = &query.attribute_filter {
        push_attribute(filter, &mut parts, &mut binds);
    }
    let matches_whole_range = !any_project && parts.len() == 1;
    if let Some(start) = query.start_time {
        parts.push("timestamp >= fromUnixTimestamp64Micro(?)".into());
        binds.push(ChBind::I64(start.timestamp_micros()));
    }
    if let Some(end) = query.end_time {
        parts.push("timestamp <= fromUnixTimestamp64Micro(?)".into());
        binds.push(ChBind::I64(end.timestamp_micros()));
    }
    Ok(Some(LogFilterSql {
        sql: parts.join(" AND "),
        binds,
        matches_whole_range,
    }))
}

/// The rule of `log_environment_filter_sql`: a record of one of the
/// environment's deployments; or one without a deployment, in the
/// environment's project, whose credentials were bound to it (the ingest
/// path's or token's environment, else the Sentry DSN's) or, when they were
/// bound to none, whose label is its name or slug; or the platform's own
/// record of it.
fn push_environment(scope: &EnvironmentLogScope, parts: &mut Vec<String>, binds: &mut Vec<ChBind>) {
    let mut any = Vec::new();
    if let Some(project_id) = scope.project_id {
        let id = scope.environment_id.to_string();
        any.push(format!(
            "(project_id = ? AND (has(?, deployment_id) \
             OR ((deployment_id IS NULL OR deployment_id = 0) AND multiIf(\
             mapContains(attributes, '{INGEST_ENVIRONMENT_ATTRIBUTE}'), \
             attributes['{INGEST_ENVIRONMENT_ATTRIBUTE}'] = ?, \
             mapContains(attributes, '{SENTRY_ENVIRONMENT_ATTRIBUTE}'), \
             attributes['{SENTRY_ENVIRONMENT_ATTRIBUTE}'] = ?, \
             has(?, lowerUTF8(ifNull(deployment_environment, ''))) \
             AND deployment_environment IS NOT NULL))))"
        ));
        binds.push(ChBind::I32(project_id));
        binds.push(ChBind::I32s(scope.spans.deployment_ids.clone()));
        binds.push(ChBind::Str(id.clone()));
        binds.push(ChBind::Str(id));
        binds.push(ChBind::Strs(scope.spans.labels.clone()));
    }
    any.push(
        "(deployment_id IS NULL AND workload_kind = 'deployment' AND workload_id = ?)".to_string(),
    );
    binds.push(ChBind::I64(i64::from(scope.environment_id)));
    parts.push(format!("({})", any.join(" OR ")));
}

/// A record without the key never matches, whatever the operator: in
/// PostgreSQL the missing value is NULL. A ClickHouse map reads a missing key
/// as the empty string, so presence is tested on its own.
fn push_attribute(filter: &LogAttributeFilter, parts: &mut Vec<String>, binds: &mut Vec<ChBind>) {
    if let Some(ty) = filter.ty {
        parts.push("attribute_types[?] = ?".into());
        binds.push(ChBind::Str(filter.key.clone()));
        binds.push(ChBind::Str(ty.as_str().to_string()));
    }
    let operator = filter.operator.sql();
    if filter.ty.is_some_and(LogAttributeType::is_numeric) {
        match numeric::sort_key(&filter.value) {
            Some(key) => {
                parts.push(format!(
                    "{} {operator} ?",
                    numeric::sort_key_sql("attributes[?]")
                ));
                binds.push(ChBind::Str(filter.key.clone()));
                binds.push(ChBind::Str(key));
            }
            // Not a number: the comparison is NULL for every record.
            None => parts.push("0".into()),
        }
    } else {
        parts.push(format!(
            "(mapContains(attributes, ?) AND attributes[?] {operator} ?)"
        ));
        binds.push(ChBind::Str(filter.key.clone()));
        binds.push(ChBind::Str(filter.key.clone()));
        binds.push(ChBind::Str(filter.value.clone()));
    }
}

/// `%search%` as a ClickHouse `LIKE` pattern that matches what PostgreSQL's
/// does. Both read `%` and `_` as wildcards. They differ on a backslash
/// before an ordinary character: PostgreSQL drops it, ClickHouse keeps it.
fn like_pattern(search: &str) -> String {
    let postgres = format!("%{search}%");
    let mut out = String::with_capacity(postgres.len());
    let mut chars = postgres.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        // Never the last character: the pattern ends with the added `%`.
        if let Some(literal) = chars.next() {
            if matches!(literal, '%' | '_' | '\\') {
                out.push('\\');
            }
            out.push(literal);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::LogSeverity;
    use temps_workload::{WorkloadKind, WorkloadRef};

    #[test]
    fn like_patterns_keep_postgres_escaping() {
        assert_eq!(like_pattern("plain"), "%plain%");
        assert_eq!(like_pattern("50%_x"), "%50%_x%");
        assert_eq!(like_pattern(r"50\%"), r"%50\%%");
        assert_eq!(like_pattern(r"a\bc"), "%abc%");
        assert_eq!(like_pattern(r"C:\\dir"), r"%C:\\dir%");
        // A trailing backslash escapes the added wildcard in PostgreSQL.
        assert_eq!(like_pattern(r"end\"), r"%end\%");
    }

    #[test]
    fn a_project_scoped_read_always_names_its_project_and_never_the_unowned_rows() {
        let workload = Some(WorkloadRef::new(WorkloadKind::Sandbox, 9));
        for query in [
            LogQuery {
                project_id: 7,
                ..Default::default()
            },
            LogQuery {
                project_id: 7,
                workload,
                ..Default::default()
            },
            // The flag alone, without a workload, lifts nothing.
            LogQuery {
                project_id: 7,
                workload_in_any_project: true,
                ..Default::default()
            },
        ] {
            let filter = log_filter(&query, None).unwrap().unwrap();
            assert!(filter.sql.starts_with("project_id = ?"), "{}", filter.sql);
            assert!(matches!(filter.binds[0], ChBind::I32(7)));
            assert_eq!(filter.matches_whole_range, query.workload.is_none());
        }
        for project_id in [0, -1] {
            let query = LogQuery {
                project_id,
                workload,
                ..Default::default()
            };
            assert!(log_filter(&query, None).unwrap().is_none());
        }
        let any = LogQuery {
            workload,
            workload_in_any_project: true,
            ..Default::default()
        };
        let filter = log_filter(&any, None).unwrap().unwrap();
        assert_eq!(filter.sql, "workload_kind = ? AND workload_id = ?");
        assert!(!filter.matches_whole_range);
    }

    #[test]
    fn every_placeholder_has_one_bind_and_no_value_is_in_the_sql() {
        let hostile = "x' OR '1'='1";
        for ty in [None, Some(LogAttributeType::Integer)] {
            let query = LogQuery {
                project_id: 7,
                environment_id: Some(3),
                severity: Some(LogSeverity::Error),
                service_name: Some(hostile.into()),
                search: Some(hostile.into()),
                trace_id: Some(hostile.into()),
                start_time: Some(chrono::Utc::now()),
                end_time: Some(chrono::Utc::now()),
                attribute_filter: Some(LogAttributeFilter {
                    key: hostile.into(),
                    ty,
                    operator: Default::default(),
                    value: "7".into(),
                }),
                ..Default::default()
            };
            let scope = EnvironmentLogScope {
                environment_id: 3,
                project_id: Some(7),
                spans: EnvironmentSpanScope {
                    deployment_ids: vec![1, 2],
                    labels: vec![hostile.into()],
                },
            };
            let filter = log_filter(&query, Some(&scope)).unwrap().unwrap();
            assert_eq!(filter.sql.matches('?').count(), filter.binds.len());
            assert!(!filter.sql.contains(hostile));
        }
    }
}
