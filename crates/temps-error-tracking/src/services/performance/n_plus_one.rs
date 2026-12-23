// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! N+1 queries: a loop that runs the same query, or the same short cycle of
//! spans containing a query, many times in a row under one parent.
//!
//! - Order matters: the repetitions must be consecutive children of the
//!   parent, so the same lookup scattered through a request is not a loop.
//! - A cycle is a block of up to [`N_PLUS_ONE_MAX_CYCLE`] children repeated
//!   back to back (`SELECT order`, `SELECT customer`, `cache.get`, ...).
//! - A child that wraps each iteration (`process item`) is looked through:
//!   its own database children are the iteration's queries.
//! - A loop counts only when its queries add up to a minimum duration, so a
//!   fast batch of cached lookups is not reported.
//! - The issue is keyed by the parent's operation and the loop's queries,
//!   not by the endpoint, so the same loop reached from two endpoints is one
//!   issue.

use std::collections::{BTreeMap, HashMap};

use temps_otel::types::{SpanKind, SpanRecord};

use super::detectors::{attribute, db_statement, is_db, truncate};

/// Default: a loop of this many iterations is an N+1.
pub const N_PLUS_ONE_MIN_REPEATS: usize = 5;
/// Default: the loop's queries take at least this long in all.
pub const N_PLUS_ONE_MIN_TOTAL_MS: f64 = 50.0;
/// Longest block of children that repeats as one iteration.
pub const N_PLUS_ONE_MAX_CYCLE: usize = 8;

/// When a loop is reported; per project, with these defaults.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NPlusOneThresholds {
    /// Iterations in a row (at least 2).
    pub min_repeats: usize,
    /// Combined duration of the loop's queries, in milliseconds.
    pub min_total_ms: f64,
}

impl Default for NPlusOneThresholds {
    fn default() -> Self {
        Self {
            min_repeats: N_PLUS_ONE_MIN_REPEATS,
            min_total_ms: N_PLUS_ONE_MIN_TOTAL_MS,
        }
    }
}

/// One loop found under one parent.
#[derive(Debug, Clone)]
pub(crate) struct QueryLoop<'a> {
    /// The parent's operation: `http.server` for a request span, otherwise
    /// the parent span's name.
    pub parent_operation: String,
    /// One iteration: its queries, and the spans that wrap them.
    pub pattern: String,
    /// The query that ran just before the loop, when there is one: usually
    /// the one that returned the rows the loop walks.
    pub source: Option<String>,
    pub iterations: usize,
    pub queries: Vec<&'a SpanRecord>,
    pub duration_ms: f64,
}

/// A child of the parent as the loop detector sees it.
struct Unit<'a> {
    /// Equal keys are the same step.
    key: String,
    /// How the step reads in a pattern.
    label: String,
    /// The database spans the step ran.
    queries: Vec<&'a SpanRecord>,
}

fn unit<'a>(span: &'a SpanRecord, children: &BTreeMap<&str, Vec<&'a SpanRecord>>) -> Unit<'a> {
    if is_db(span) {
        let statement = db_statement(span);
        return Unit {
            key: format!("q\u{1f}{statement}"),
            label: statement,
            queries: vec![span],
        };
    }
    let name = truncate(&span.name);
    let inner: Vec<&SpanRecord> = children
        .get(span.span_id.as_str())
        .map(|kids| kids.iter().copied().filter(|kid| is_db(kid)).collect())
        .unwrap_or_default();
    if inner.is_empty() {
        return Unit {
            key: format!("o\u{1f}{name}"),
            label: name,
            queries: Vec::new(),
        };
    }
    let statements: Vec<String> = inner.iter().map(|span| db_statement(span)).collect();
    Unit {
        key: format!("w\u{1f}{name}\u{1f}{}", statements.join("\u{1f}")),
        label: truncate(&format!("{name}: {}", statements.join("; "))),
        queries: inner,
    }
}

/// The operation a loop's parent performs, stable across endpoints.
pub(crate) fn parent_operation(parent: Option<&SpanRecord>) -> String {
    let Some(parent) = parent else {
        return "unknown".to_string();
    };
    match parent.kind {
        SpanKind::Server
            if attribute(parent, &["http.request.method", "http.method"]).is_some() =>
        {
            "http.server".to_string()
        }
        SpanKind::Server if attribute(parent, &["rpc.system"]).is_some() => {
            "rpc.server".to_string()
        }
        SpanKind::Server => "server".to_string(),
        SpanKind::Consumer => "messaging.consumer".to_string(),
        _ => truncate(&parent.name),
    }
}

/// The loops among `siblings` (children of `parent`, in start order).
pub(crate) fn find_loops<'a>(
    parent: Option<&SpanRecord>,
    siblings: &[&'a SpanRecord],
    children: &BTreeMap<&str, Vec<&'a SpanRecord>>,
    thresholds: NPlusOneThresholds,
) -> Vec<QueryLoop<'a>> {
    let min_repeats = thresholds.min_repeats.max(2);
    let n = siblings.len();
    if n < min_repeats {
        return Vec::new();
    }
    let units: Vec<Unit<'a>> = siblings.iter().map(|span| unit(span, children)).collect();
    if units.iter().all(|unit| unit.queries.is_empty()) {
        return Vec::new();
    }
    // Interned keys, so comparisons are integer compares.
    let mut interned: HashMap<&str, u32> = HashMap::new();
    let ids: Vec<u32> = units
        .iter()
        .map(|unit| {
            let next = interned.len() as u32;
            *interned.entry(unit.key.as_str()).or_insert(next)
        })
        .collect();
    // run[p - 1][j]: how many positions from j on match the one p later.
    let max_cycle = N_PLUS_ONE_MAX_CYCLE.min(n / min_repeats);
    let runs: Vec<Vec<u32>> = (1..=max_cycle)
        .map(|period| {
            let mut run = vec![0u32; n + 1];
            for j in (0..n.saturating_sub(period)).rev() {
                if ids[j] == ids[j + period] {
                    run[j] = run[j + 1] + 1;
                }
            }
            run
        })
        .collect();

    let mut loops = Vec::new();
    let mut i = 0;
    while i < n {
        let found = (1..=max_cycle).find_map(|period| {
            let iterations = runs[period - 1][i] as usize / period + 1;
            // A run of two or more iterations ends inside the children, so
            // the block slice is in bounds.
            (iterations >= min_repeats
                && units[i..i + period]
                    .iter()
                    .any(|unit| !unit.queries.is_empty()))
            .then_some((period, iterations))
        });
        let Some((period, iterations)) = found else {
            i += 1;
            continue;
        };
        let end = i + period * iterations;
        let queries: Vec<&SpanRecord> = units[i..end]
            .iter()
            .flat_map(|unit| unit.queries.iter().copied())
            .collect();
        let duration_ms: f64 = queries.iter().map(|span| span.duration_ms.max(0.0)).sum();
        if duration_ms >= thresholds.min_total_ms {
            let pattern = truncate(
                &units[i..i + period]
                    .iter()
                    .map(|unit| unit.label.as_str())
                    .collect::<Vec<_>>()
                    .join(" → "),
            );
            let source = i
                .checked_sub(1)
                .map(|before| &units[before])
                .filter(|before| before.queries.len() == 1 && before.key.starts_with('q'))
                .map(|before| before.label.clone());
            loops.push(QueryLoop {
                parent_operation: parent_operation(parent),
                pattern,
                source,
                iterations,
                queries,
                duration_ms,
            });
        }
        i = end;
    }
    loops
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone, Utc};
    use temps_otel::types::{ResourceInfo, SpanStatusCode};

    fn span(id: &str, parent: Option<&str>, name: &str, start_ms: i64, ms: i64) -> SpanRecord {
        let start = Utc
            .with_ymd_and_hms(2026, 11, 20, 10, 0, 0)
            .single()
            .expect("time")
            + Duration::milliseconds(start_ms);
        SpanRecord {
            ingest_identity: None,
            project_id: 1,
            deployment_id: None,
            resource: ResourceInfo {
                service_name: "shop-api".into(),
                service_version: None,
                deployment_environment: None,
                attributes: BTreeMap::new(),
            },
            trace_id: "5c1d3f0a9e8b47c2a6d4e1f2b3c4d5e6".into(),
            span_id: id.into(),
            parent_span_id: parent.map(str::to_string),
            name: name.into(),
            kind: SpanKind::Internal,
            start_time: start,
            end_time: start + Duration::milliseconds(ms),
            duration_ms: ms as f64,
            status_code: SpanStatusCode::Ok,
            status_message: String::new(),
            attributes: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    fn query(id: &str, parent: &str, statement: &str, start_ms: i64, ms: i64) -> SpanRecord {
        let mut span = span(id, Some(parent), "SELECT", start_ms, ms);
        span.kind = SpanKind::Client;
        span.attributes
            .insert("db.system".into(), "postgresql".into());
        span.attributes
            .insert("db.statement".into(), statement.into());
        span
    }

    fn loops_in(spans: &[SpanRecord], parent: &str) -> Vec<(String, usize, f64)> {
        let mut children: BTreeMap<&str, Vec<&SpanRecord>> = BTreeMap::new();
        for span in spans {
            if let Some(p) = span.parent_span_id.as_deref() {
                children.entry(p).or_default().push(span);
            }
        }
        for kids in children.values_mut() {
            kids.sort_by_key(|span| span.start_time);
        }
        let parent_span = spans.iter().find(|span| span.span_id == parent);
        let siblings = children.get(parent).cloned().unwrap_or_default();
        find_loops(
            parent_span,
            &siblings,
            &children,
            NPlusOneThresholds::default(),
        )
        .into_iter()
        .map(|found| (found.pattern, found.iterations, found.duration_ms))
        .collect()
    }

    #[test]
    fn a_cycle_of_two_queries_is_one_loop() {
        let mut spans = vec![span("root", None, "GET /orders", 0, 900)];
        for n in 0..6 {
            spans.push(query(
                &format!("o{n}"),
                "root",
                &format!("SELECT * FROM orders WHERE id = {n}"),
                n * 40,
                10,
            ));
            spans.push(query(
                &format!("c{n}"),
                "root",
                &format!("SELECT * FROM customers WHERE id = {n}"),
                n * 40 + 20,
                10,
            ));
        }
        assert_eq!(
            loops_in(&spans, "root"),
            vec![(
                "SELECT * FROM orders WHERE id = ? → SELECT * FROM customers WHERE id = ?"
                    .to_string(),
                6,
                120.0
            )]
        );
    }

    #[test]
    fn a_cycle_may_include_spans_that_are_not_queries() {
        let mut spans = vec![span("root", None, "GET /feed", 0, 900)];
        for n in 0..5 {
            spans.push(span(&format!("k{n}"), Some("root"), "cache.get", n * 40, 2));
            spans.push(query(
                &format!("q{n}"),
                "root",
                &format!("SELECT * FROM posts WHERE id = {n}"),
                n * 40 + 5,
                15,
            ));
        }
        let found = loops_in(&spans, "root");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, "cache.get → SELECT * FROM posts WHERE id = ?");
        assert_eq!(found[0].1, 5);
        assert_eq!(found[0].2, 75.0, "only the queries count toward the floor");

        // A cycle made of spans that are not queries is not an N+1.
        let mut no_query = vec![span("root", None, "GET /feed", 0, 900)];
        for n in 0..6 {
            no_query.push(span(
                &format!("k{n}"),
                Some("root"),
                "cache.get",
                n * 40,
                30,
            ));
        }
        assert!(loops_in(&no_query, "root").is_empty());
    }

    #[test]
    fn the_same_query_out_of_order_is_not_a_loop() {
        let mut spans = vec![span("root", None, "GET /report", 0, 900)];
        let others = [
            "SELECT * FROM a",
            "SELECT * FROM b",
            "SELECT * FROM c",
            "SELECT * FROM d",
        ];
        for n in 0..5 {
            spans.push(query(
                &format!("q{n}"),
                "root",
                &format!("SELECT * FROM rates WHERE day = {n}"),
                n * 100,
                30,
            ));
            if let Some(other) = others.get(n as usize) {
                spans.push(query(&format!("x{n}"), "root", other, n * 100 + 50, 30));
            }
        }
        assert!(loops_in(&spans, "root").is_empty());
    }

    #[test]
    fn the_query_before_the_loop_is_its_source() {
        let mut spans = vec![
            span("root", None, "GET /cart", 0, 900),
            query(
                "list",
                "root",
                "SELECT id FROM items WHERE cart_id = 9",
                0,
                5,
            ),
        ];
        for n in 0..5 {
            spans.push(query(
                &format!("q{n}"),
                "root",
                &format!("SELECT * FROM prices WHERE item_id = {n}"),
                10 + n * 20,
                15,
            ));
        }
        let mut children: BTreeMap<&str, Vec<&SpanRecord>> = BTreeMap::new();
        for span in &spans[1..] {
            children.entry("root").or_default().push(span);
        }
        let siblings = children["root"].clone();
        let found = find_loops(
            Some(&spans[0]),
            &siblings,
            &children,
            NPlusOneThresholds::default(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].source.as_deref(),
            Some("SELECT id FROM items WHERE cart_id = ?")
        );
        assert_eq!(found[0].parent_operation, "GET /cart", "an internal parent");
    }

    #[test]
    fn thresholds_come_from_the_caller() {
        let mut spans = vec![span("root", None, "GET /cart", 0, 900)];
        for n in 0..3 {
            spans.push(query(&format!("q{n}"), "root", "SELECT 1", n * 10, 4));
        }
        let mut children: BTreeMap<&str, Vec<&SpanRecord>> = BTreeMap::new();
        for span in &spans[1..] {
            children.entry("root").or_default().push(span);
        }
        let siblings = children["root"].clone();
        let strict = find_loops(None, &siblings, &children, NPlusOneThresholds::default());
        assert!(strict.is_empty());
        let loose = find_loops(
            None,
            &siblings,
            &children,
            NPlusOneThresholds {
                min_repeats: 3,
                min_total_ms: 10.0,
            },
        );
        assert_eq!(loose.len(), 1);
        assert_eq!(loose[0].parent_operation, "unknown");
    }
}
