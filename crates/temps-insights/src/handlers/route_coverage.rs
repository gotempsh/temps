// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Every route this crate serves, walked for the handler checks AGENTS.md
//! asks of each one: 401 without credentials, 403 for the wrong role and for
//! another project's credential, the success status and body on a real
//! database, and the Problem Details shape of an error.
//!
//! [`ROUTES`] is checked against the crate's OpenAPI document, so a route
//! added without an entry here fails.

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::http::StatusCode;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use serde_json::Value;
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_analytics_funnels::services::service::{
    CreateFunnelRequest, CreateFunnelStep, FunnelService,
};
use temps_authz::{AuthContext, Role};
use temps_flags::services::flag_service::CreateFlag;
use temps_flags::{FlagService, FlagValueType, FlagVariant};

use super::test_support::{admin, deployment_token, empty_db, reader, send, state, state_on};
use crate::persons::db_tests::{create_project, create_visitor, test_db};

/// One route, with a request its extractors accept, so a refusal comes
/// from the guards and not from a malformed request.
struct Route {
    op: &'static str,
    method: &'static str,
    /// Project 1, every other id 1.
    uri: &'static str,
    body: Option<&'static str>,
    /// Needs a write permission, which a reader lacks.
    write: bool,
}

const fn route(
    op: &'static str,
    method: &'static str,
    uri: &'static str,
    body: Option<&'static str>,
    write: bool,
) -> Route {
    Route {
        op,
        method,
        uri,
        body,
        write,
    }
}

const ROUTES: &[Route] = &[
    route("get_insights_capabilities", "GET", "/projects/1/insights/capabilities", None, false),
    route("search_analytics_persons", "GET", "/projects/1/analytics/persons?q=u1", None, false),
    route("get_analytics_person", "GET", "/projects/1/analytics/persons/profile?user_id=u1", None, false),
    route("get_analytics_person_timeline", "GET", "/projects/1/analytics/persons/timeline?user_id=u1", None, false),
    route("unlink_analytics_visitor", "POST", "/projects/1/analytics/persons/unlink", Some(r#"{"visitor_id":1}"#), true),
    route("delete_analytics_person", "POST", "/projects/1/analytics/persons/deletions", Some(r#"{"user_id":"u1"}"#), true),
    route("list_analytics_person_deletions", "GET", "/projects/1/analytics/persons/deletions", None, false),
    route("get_analytics_person_deletion", "GET", "/projects/1/analytics/persons/deletions/1", None, false),
    route("get_experiment_safety_settings", "GET", "/projects/1/experiment-safety-settings", None, false),
    route("update_experiment_safety_settings", "PUT", "/projects/1/experiment-safety-settings", Some("{}"), true),
    route("list_experiments", "GET", "/projects/1/experiments", None, false),
    route(
        "create_experiment",
        "POST",
        "/projects/1/experiments",
        Some(r#"{"name":"Checkout","flag_key":"checkout","control_variant":"control","primary_goal_id":1}"#),
        true,
    ),
    route("get_experiment", "GET", "/projects/1/experiments/1", None, false),
    route("update_experiment", "PATCH", "/projects/1/experiments/1", Some(r#"{"name":"Renamed"}"#), true),
    route("delete_experiment", "DELETE", "/projects/1/experiments/1", None, true),
    route("start_experiment", "POST", "/projects/1/experiments/1/start", None, true),
    route("stop_experiment", "POST", "/projects/1/experiments/1/stop", Some(r#"{"reason":"Done"}"#), true),
    route("duplicate_experiment", "POST", "/projects/1/experiments/1/duplicate", None, true),
    route("get_experiment_results", "GET", "/projects/1/experiments/1/results", None, false),
    route("export_events_csv", "GET", "/projects/1/exports/events.csv", None, false),
    route("export_breakdown_csv", "GET", "/projects/1/exports/breakdown.csv?group_by=country", None, false),
    route("export_funnel_csv", "GET", "/projects/1/exports/funnels/1", None, false),
    route("list_ai_cost_by_customer", "GET", "/projects/1/insights/ai-cost/customers", None, false),
    route("list_deployment_impacts", "GET", "/projects/1/insights/deployments", None, false),
    route("get_deployment_impact", "GET", "/projects/1/insights/deployments/1/impact", None, false),
    route("rank_errors_by_impact", "GET", "/projects/1/insights/errors", None, false),
    route("explain_funnel_drop_off", "GET", "/projects/1/insights/funnels/1/drop-off?step=1", None, false),
    route(
        "get_change_impact",
        "GET",
        "/projects/1/insights/impact?change_kind=instant&at=2026-11-20T10:00:00Z",
        None,
        false,
    ),
    route(
        "get_incident_impact",
        "GET",
        "/projects/1/insights/incident-impact?source=window&start=2026-11-19T10:00:00Z&end=2026-11-19T11:00:00Z",
        None,
        false,
    ),
    route("compare_page_speed_conversion", "GET", "/projects/1/insights/page-speed", None, false),
    route("get_retention", "GET", "/projects/1/insights/retention", None, false),
    route("explain_what_changed", "GET", "/projects/1/insights/what-changed?metric=visitors", None, false),
    route("list_saved_insights", "GET", "/projects/1/saved-insights", None, false),
    route(
        "create_saved_insight",
        "POST",
        "/projects/1/saved-insights",
        Some(r#"{"name":"Errors","definition":{"kind":"what_changed","metric":"error_rate"}}"#),
        true,
    ),
    route("get_saved_insight", "GET", "/projects/1/saved-insights/1", None, false),
    route("update_saved_insight", "PATCH", "/projects/1/saved-insights/1", Some(r#"{"name":"Renamed"}"#), true),
    route("delete_saved_insight", "DELETE", "/projects/1/saved-insights/1", None, true),
];

fn operations_in_the_api_doc() -> BTreeSet<String> {
    let doc = super::openapi();
    doc.paths
        .paths
        .values()
        .flat_map(|item| {
            [&item.get, &item.post, &item.put, &item.patch, &item.delete]
                .into_iter()
                .flatten()
                .filter_map(|op| op.operation_id.clone())
                .collect::<Vec<_>>()
        })
        .collect()
}

#[test]
fn every_documented_route_is_in_the_table() {
    let documented = operations_in_the_api_doc();
    let walked: BTreeSet<String> = ROUTES.iter().map(|r| r.op.to_string()).collect();
    assert_eq!(
        documented, walked,
        "a route is missing from ROUTES, or ROUTES names one that is gone"
    );
}

async fn status(route: &Route, auth: Option<AuthContext>) -> StatusCode {
    send(
        state(empty_db()),
        route.method,
        route.uri,
        auth,
        route.body,
        false,
    )
    .await
    .0
}

#[tokio::test]
async fn every_route_refuses_a_request_without_credentials() {
    for route in ROUTES {
        assert_eq!(
            status(route, None).await,
            StatusCode::UNAUTHORIZED,
            "{}",
            route.op
        );
    }
}

#[tokio::test]
async fn every_route_refuses_a_role_without_its_permission() {
    let no_analytics =
        || AuthContext::new_session(super::test_support::test_user(), Role::MetricsIngest);
    for route in ROUTES {
        assert_eq!(
            status(route, Some(no_analytics())).await,
            StatusCode::FORBIDDEN,
            "{} with a role that has no analytics permission",
            route.op
        );
        if route.write {
            assert_eq!(
                status(route, Some(reader())).await,
                StatusCode::FORBIDDEN,
                "{} needs a write permission a reader lacks",
                route.op
            );
        }
    }
}

#[tokio::test]
async fn every_route_refuses_a_credential_for_another_project() {
    for route in ROUTES {
        assert_eq!(
            status(route, Some(deployment_token(2))).await,
            StatusCode::FORBIDDEN,
            "{} with project 2's credential",
            route.op
        );
    }
}

/// A Problem Details body (RFC 7807) saying what failed.
fn assert_problem(op: &str, status: StatusCode, body: &Value) {
    assert!(status.is_client_error(), "{op}: {status} {body}");
    for field in ["type", "title", "detail"] {
        assert!(
            body[field].as_str().is_some_and(|v| !v.is_empty()),
            "{op}: no {field} in {body}"
        );
    }
}

/// The request that must fail: an id no row has, in a live project, for a
/// route that names one; otherwise a project that does not exist.
fn failing_uri(uri: &str, project: i32) -> String {
    let (path, query) = uri
        .split_once('?')
        .map_or((uri, None), |(p, q)| (p, Some(q)));
    let rest = path
        .strip_prefix("/projects/1/")
        .expect("every route is under a project");
    let names_an_id = rest.split('/').any(|segment| segment == "1");
    let (project, rest) = if names_an_id {
        let rest: Vec<&str> = rest
            .split('/')
            .map(|segment| if segment == "1" { "987654" } else { segment })
            .collect();
        (project, rest.join("/"))
    } else {
        (project + 10_000, rest.to_string())
    };
    match query {
        Some(query) => format!("/projects/{project}/{rest}?{query}"),
        None => format!("/projects/{project}/{rest}"),
    }
}

#[test]
fn a_failing_request_names_a_missing_row() {
    assert_eq!(
        failing_uri("/projects/1/experiments/1/stop", 7),
        "/projects/7/experiments/987654/stop"
    );
    assert_eq!(
        failing_uri("/projects/1/saved-insights/1", 1),
        "/projects/1/saved-insights/987654"
    );
    assert_eq!(
        failing_uri("/projects/1/insights/funnels/1/drop-off?step=1", 1),
        "/projects/1/insights/funnels/987654/drop-off?step=1"
    );
    assert_eq!(
        failing_uri("/projects/1/insights/errors", 1),
        "/projects/10001/insights/errors"
    );
}

/// The ids the success walk creates, substituted into each URI.
struct Fixture {
    project: i32,
    visitor: i32,
    goal: i32,
    funnel: i32,
    deployment: i32,
}

async fn fixture(db: &Arc<DatabaseConnection>) -> Fixture {
    // The admin the requests run as, so writes that record who made them
    // have a user to point at.
    let user: temps_entities::users::ActiveModel = super::test_support::test_user().into();
    user.insert(db.as_ref()).await.expect("user");
    let (project, environment) = create_project(db.as_ref(), "route-walk").await;
    let visitor = create_visitor(
        db.as_ref(),
        project,
        environment,
        "v-walk",
        Some("u1"),
        None,
        1,
    )
    .await;
    // A second visitor, so unlinking one leaves the person.
    create_visitor(
        db.as_ref(),
        project,
        environment,
        "v-walk-2",
        Some("u1"),
        None,
        2,
    )
    .await;
    let goal = AnalyticsGoalService::new(db.clone())
        .create(
            project,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal")
        .id;
    let funnel = FunnelService::new(db.clone())
        .create_funnel(
            project,
            CreateFunnelRequest {
                name: "Checkout".into(),
                description: None,
                steps: ["view_cart", "pay"]
                    .into_iter()
                    .map(|name| CreateFunnelStep {
                        event_name: name.into(),
                        event_filter: vec![],
                    })
                    .collect(),
            },
        )
        .await
        .expect("funnel");
    let variant = |key: &str| FlagVariant {
        key: key.into(),
        value: serde_json::json!(key),
        description: None,
    };
    FlagService::new(db.clone())
        .create(
            project,
            CreateFlag {
                key: "checkout".into(),
                value_type: FlagValueType::String,
                default_value: serde_json::json!("control"),
                description: None,
                client_visible: true,
                variants: vec![variant("control"), variant("test")],
                exposure_sample_rate: 0.1,
            },
        )
        .await
        .expect("flag");
    let now = Utc::now();
    let deployment = temps_entities::deployments::ActiveModel {
        project_id: Set(project),
        environment_id: Set(environment),
        slug: Set("d-route-walk".into()),
        state: Set("completed".into()),
        metadata: Set(Some(
            temps_entities::deployments::DeploymentMetadata::default(),
        )),
        ready_at: Set(Some(now - Duration::hours(30))),
        created_at: Set(now - Duration::hours(30)),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("deployment")
    .id;
    Fixture {
        project,
        visitor,
        goal,
        funnel,
        deployment,
    }
}

/// Walk every route as an admin on a migrated database: each answers with
/// its success status and the body it documents, then each answers an
/// error with Problem Details.
#[tokio::test]
async fn every_route_succeeds_and_fails_as_documented_on_a_real_database() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let f = fixture(&db).await;
    let state = state_on(db.clone());
    let p = f.project;
    let mut reached = BTreeSet::new();
    let call = |method: &'static str, uri: String, body: Option<String>| {
        let state = state.clone();
        async move { send(state, method, &uri, Some(admin()), body.as_deref(), false).await }
    };
    macro_rules! ok {
        ($op:literal, $method:literal, $status:expr, $uri:expr, $body:expr) => {{
            let (status, body) = call($method, $uri, $body).await;
            assert_eq!(status, $status, "{}: {}", $op, body);
            reached.insert($op);
            body
        }};
    }
    // Every body is checked before failing, so one run names every miss.
    let mut misses: Vec<String> = Vec::new();
    macro_rules! check {
        ($cond:expr, $($fmt:tt)+) => {
            if !$cond {
                misses.push(format!($($fmt)+));
            }
        };
    }
    macro_rules! check_eq {
        ($left:expr, $right:expr, $($fmt:tt)+) => {
            if $left != $right {
                misses.push(format!("{} != {}: {}", stringify!($left), stringify!($right), format!($($fmt)+)));
            }
        };
    }

    let caps = ok!(
        "get_insights_capabilities",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/capabilities"),
        None
    );
    check!(
        caps["features"].as_array().is_some_and(|f| !f.is_empty()),
        "{caps}"
    );
    let found = ok!(
        "search_analytics_persons",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons?q=u1"),
        None
    );
    check_eq!(found["persons"][0]["user_id"], "u1", "{found}");
    let person = ok!(
        "get_analytics_person",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons/profile?user_id=u1"),
        None
    );
    check_eq!(person["person"]["user_id"], "u1", "{person}");
    let timeline = ok!(
        "get_analytics_person_timeline",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons/timeline?user_id=u1"),
        None
    );
    check!(timeline["items"].is_array(), "{timeline}");
    let unlinked = ok!(
        "unlink_analytics_visitor",
        "POST",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons/unlink"),
        Some(format!(r#"{{"visitor_id":{}}}"#, f.visitor))
    );
    check_eq!(unlinked["visitor_id"], f.visitor, "{unlinked}");

    let settings = ok!(
        "get_experiment_safety_settings",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/experiment-safety-settings"),
        None
    );
    check!(
        settings["min_exposed_per_variant"].is_number(),
        "{settings}"
    );
    let saved = ok!(
        "update_experiment_safety_settings",
        "PUT",
        StatusCode::OK,
        format!("/projects/{p}/experiment-safety-settings"),
        Some(r#"{"min_exposed_per_variant":150}"#.into())
    );
    check_eq!(saved["min_exposed_per_variant"], 150, "{saved}");

    let created = ok!(
        "create_experiment",
        "POST",
        StatusCode::CREATED,
        format!("/projects/{p}/experiments"),
        Some(format!(
            r#"{{"name":"Checkout","flag_key":"checkout","control_variant":"control","primary_goal_id":{}}}"#,
            f.goal
        ))
    );
    check_eq!(created["status"], "draft", "{created}");
    let x = created["id"].as_i64().expect("experiment id");
    let listed = ok!(
        "list_experiments",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/experiments"),
        None
    );
    check_eq!(listed["total"], 1, "{listed}");
    let one = ok!(
        "get_experiment",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{x}"),
        None
    );
    check_eq!(one["flag_key"], "checkout", "{one}");
    let renamed = ok!(
        "update_experiment",
        "PATCH",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{x}"),
        Some(r#"{"name":"Checkout copy"}"#.into())
    );
    check_eq!(renamed["name"], "Checkout copy", "{renamed}");
    let started = ok!(
        "start_experiment",
        "POST",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{x}/start"),
        None
    );
    check_eq!(started["status"], "running", "{started}");
    let results = ok!(
        "get_experiment_results",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{x}/results"),
        None
    );
    check_eq!(results["experiment_id"], x, "{results}");
    let stopped = ok!(
        "stop_experiment",
        "POST",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{x}/stop"),
        Some(r#"{"reason":"Done"}"#.into())
    );
    check_eq!(stopped["status"], "stopped", "{stopped}");
    let copy = ok!(
        "duplicate_experiment",
        "POST",
        StatusCode::CREATED,
        format!("/projects/{p}/experiments/{x}/duplicate"),
        None
    );
    check_eq!(copy["experiment"]["status"], "draft", "{copy}");
    check_eq!(copy["experiment"]["name"], "Checkout copy (2)", "{copy}");
    check_eq!(copy["needs_fixing"], serde_json::json!([]), "{copy}");
    let draft = copy["experiment"]["id"].as_i64().expect("draft id");
    ok!(
        "delete_experiment",
        "DELETE",
        StatusCode::OK,
        format!("/projects/{p}/experiments/{draft}"),
        None
    );

    ok!(
        "export_events_csv",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/exports/events.csv"),
        None
    );
    ok!(
        "export_breakdown_csv",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/exports/breakdown.csv?group_by=country"),
        None
    );
    ok!(
        "export_funnel_csv",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/exports/funnels/{}", f.funnel),
        None
    );

    let cost = ok!(
        "list_ai_cost_by_customer",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/ai-cost/customers"),
        None
    );
    check_eq!(cost["project_id"], p, "{cost}");
    let deployments = ok!(
        "list_deployment_impacts",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/deployments"),
        None
    );
    check_eq!(
        deployments["deployments"][0]["deployment_id"],
        f.deployment,
        "{deployments}"
    );
    let impact = ok!(
        "get_deployment_impact",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/deployments/{}/impact", f.deployment),
        None
    );
    check_eq!(impact["change"]["id"], f.deployment, "{impact}");
    check!(impact["comparisons"].is_array(), "{impact}");
    let errors = ok!(
        "rank_errors_by_impact",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/errors"),
        None
    );
    check!(errors["error_groups"].is_array(), "{errors}");
    let drop_off = ok!(
        "explain_funnel_drop_off",
        "GET",
        StatusCode::OK,
        format!(
            "/projects/{p}/insights/funnels/{}/drop-off?step=1",
            f.funnel
        ),
        None
    );
    check_eq!(drop_off["funnel_id"], f.funnel, "{drop_off}");
    let at = (Utc::now() - Duration::hours(30)).format("%Y-%m-%dT%H:%M:%SZ");
    let change = ok!(
        "get_change_impact",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/impact?change_kind=instant&at={at}"),
        None
    );
    check_eq!(change["change"]["kind"], "instant", "{change}");
    check_eq!(change["project_id"], p, "{change}");
    let start = (Utc::now() - Duration::hours(3)).format("%Y-%m-%dT%H:%M:%SZ");
    let end = (Utc::now() - Duration::hours(2)).format("%Y-%m-%dT%H:%M:%SZ");
    let incident = ok!(
        "get_incident_impact",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/incident-impact?source=window&start={start}&end={end}"),
        None
    );
    check!(incident["metrics"].is_array(), "{incident}");
    let speed = ok!(
        "compare_page_speed_conversion",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/page-speed"),
        None
    );
    check_eq!(speed["goal_id"], f.goal, "{speed}");
    let retention = ok!(
        "get_retention",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/retention"),
        None
    );
    check!(retention["cohorts"].is_array(), "{retention}");
    let changed = ok!(
        "explain_what_changed",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/insights/what-changed?metric=visitors"),
        None
    );
    check_eq!(changed["metric"], "visitors", "{changed}");
    check!(changed["causes"].is_array(), "{changed}");

    let insight = ok!(
        "create_saved_insight",
        "POST",
        StatusCode::CREATED,
        format!("/projects/{p}/saved-insights"),
        Some(
            r#"{"name":"Errors","definition":{"kind":"what_changed","metric":"error_rate"}}"#
                .into()
        )
    );
    let i = insight["id"].as_i64().expect("saved insight id");
    let insights = ok!(
        "list_saved_insights",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/saved-insights"),
        None
    );
    check_eq!(insights["total"], 1, "{insights}");
    let got = ok!(
        "get_saved_insight",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/saved-insights/{i}"),
        None
    );
    check_eq!(got["name"], "Errors", "{got}");
    let updated = ok!(
        "update_saved_insight",
        "PATCH",
        StatusCode::OK,
        format!("/projects/{p}/saved-insights/{i}"),
        Some(r#"{"name":"Error rate"}"#.into())
    );
    check_eq!(updated["name"], "Error rate", "{updated}");
    ok!(
        "delete_saved_insight",
        "DELETE",
        StatusCode::OK,
        format!("/projects/{p}/saved-insights/{i}"),
        None
    );

    // Last: a deletion removes the person the reads above needed.
    let queued = ok!(
        "delete_analytics_person",
        "POST",
        StatusCode::ACCEPTED,
        format!("/projects/{p}/analytics/persons/deletions"),
        Some(r#"{"user_id":"u1"}"#.into())
    );
    let job = queued["id"].as_i64().expect("deletion id");
    let jobs = ok!(
        "list_analytics_person_deletions",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons/deletions"),
        None
    );
    check_eq!(jobs["total"], 1, "{jobs}");
    let one_job = ok!(
        "get_analytics_person_deletion",
        "GET",
        StatusCode::OK,
        format!("/projects/{p}/analytics/persons/deletions/{job}"),
        None
    );
    check_eq!(one_job["id"], job, "{one_job}");

    assert!(misses.is_empty(), "{}", misses.join("\n"));
    let all: BTreeSet<&str> = ROUTES.iter().map(|r| r.op).collect();
    assert_eq!(reached, all, "every route is walked for success");

    // Errors: an unknown id in a live project, or an unknown project.
    let mut failed = BTreeSet::new();
    for route in ROUTES {
        let uri = failing_uri(route.uri, p);
        let (status, body) = call(route.method, uri.clone(), route.body.map(str::to_string)).await;
        if !status.is_client_error() {
            misses.push(format!("{} {uri}: {status} {body}", route.op));
            continue;
        }
        assert_problem(route.op, status, &body);
        failed.insert(route.op);
    }
    assert!(misses.is_empty(), "{}", misses.join("\n"));
    assert_eq!(failed, all, "every route is walked for an error");
}

/// Stop, through the route: 409 before the experiment runs, 404 naming an
/// unknown id, a stop that ends it and is audited, and a stop that resumes
/// one a failed attempt left `stopping` with that attempt's reason.
#[tokio::test]
async fn stop_ends_a_running_experiment_and_resumes_a_stopping_one() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    let f = fixture(&db).await;
    let audit = Arc::new(super::test_support::RecordingAuditLogger::default());
    let state = {
        let mut state =
            Arc::try_unwrap(state_on(db.clone())).unwrap_or_else(|_| unreachable!("fresh state"));
        state.audit_service = audit.clone();
        Arc::new(state)
    };
    let p = f.project;
    let call = |method: &'static str, uri: String, body: Option<String>| {
        let state = state.clone();
        async move { send(state, method, &uri, Some(admin()), body.as_deref(), false).await }
    };
    let stop = |id: i64, reason: &str| {
        call(
            "POST",
            format!("/projects/{p}/experiments/{id}/stop"),
            Some(format!(r#"{{"reason":"{reason}","serve_control":true}}"#)),
        )
    };
    let create = |name: &str| {
        call(
            "POST",
            format!("/projects/{p}/experiments"),
            Some(format!(
                r#"{{"name":"{name}","flag_key":"checkout","control_variant":"control","primary_goal_id":{}}}"#,
                f.goal
            )),
        )
    };

    let (status, created) = create("Checkout").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let x = created["id"].as_i64().expect("experiment id");

    let (status, body) = stop(x, "Too early").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_problem("stop a draft", status, &body);
    assert!(
        body["detail"].as_str().is_some_and(|d| d.contains("draft")),
        "{body}"
    );

    let (status, body) = stop(987_654, "Unknown").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_problem("stop an unknown experiment", status, &body);
    assert!(
        body["detail"]
            .as_str()
            .is_some_and(|d| d.contains("987654")),
        "{body}"
    );

    let (status, body) = call("POST", format!("/projects/{p}/experiments/{x}/start"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, stopped) = stop(x, "Enough data").await;
    assert_eq!(status, StatusCode::OK, "{stopped}");
    assert_eq!(stopped["status"], "stopped", "{stopped}");
    assert_eq!(stopped["stop_reason"], "Enough data", "{stopped}");
    assert_eq!(stopped["stop_serve_control"], true, "{stopped}");
    assert_eq!(stopped["stopped_by"], 1, "{stopped}");
    assert!(stopped["stopped_at"].is_string(), "{stopped}");
    let stops: Vec<_> = audit
        .entries
        .lock()
        .expect("audit entries")
        .iter()
        .filter(|(op, _)| op == "EXPERIMENT_STOPPED")
        .map(|(_, entry)| entry.to_string())
        .collect();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert!(stops[0].contains("Enough data"), "{stops:?}");

    // A second experiment on the flag, left `stopping` by an attempt that
    // failed part way and released its claim.
    let (_, copy) = call(
        "POST",
        format!("/projects/{p}/experiments/{x}/duplicate"),
        None,
    )
    .await;
    let y = copy["experiment"]["id"].as_i64().expect("copy id");
    let (status, body) = call("POST", format!("/projects/{p}/experiments/{y}/start"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    sea_orm::ConnectionTrait::execute_unprepared(
        db.as_ref(),
        &format!(
            "UPDATE experiments SET status = 'stopping', stop_claimed_at = NULL, \
             stop_outcome = 'stopped', stop_reason = 'First attempt' WHERE id = {y}"
        ),
    )
    .await
    .expect("leave the experiment stopping");

    let (status, resumed) = stop(y, "Second attempt").await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "stopped", "{resumed}");
    assert_eq!(
        resumed["stop_reason"], "First attempt",
        "the first attempt's reason stands: {resumed}"
    );

    let (status, body) = stop(y, "Again").await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "a stopped experiment stays stopped: {body}"
    );
}
