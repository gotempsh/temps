// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use std::sync::Mutex;

use axum::extract::{Extension, State};
use axum::routing::{post, put};
use axum::Router;
use serde::Deserialize;
use temps_core::{ChangeRequesterKind, Clearance};
use tower::ServiceExt as _;

use super::*;
use crate::approvals::replay::run_approved_request;
use crate::approvals::test_support::{
    metadata, session_of, user, MemoryApprovals, RecordingAudit, ScriptedAuthorizer,
};
use crate::permissions::Role;
use crate::RequireAuth;

const REQUESTER: i32 = 3;
const APPROVER: i32 = 7;

struct Harness {
    gate: ApprovalGate,
    authorizer: Arc<ScriptedAuthorizer>,
    approvals: Arc<MemoryApprovals>,
    audit: Arc<RecordingAudit>,
}

fn harness_with(authorizer: Arc<ScriptedAuthorizer>, approvals: Arc<MemoryApprovals>) -> Harness {
    let audit = Arc::new(RecordingAudit::default());
    Harness {
        gate: ApprovalGate::new(authorizer.clone(), approvals.clone(), audit.clone()),
        authorizer,
        approvals,
        audit,
    }
}

fn harness(decision: SensitiveActionDecision) -> Harness {
    harness_with(
        ScriptedAuthorizer::new(decision),
        Arc::new(MemoryApprovals::default()),
    )
}

fn held() -> ReplayableRequest {
    ReplayableRequest {
        method: Method::POST,
        uri: "/api/projects".to_string(),
        body: Bytes::from_static(br#"{"name":"shop"}"#),
    }
}

fn submission() -> ApprovalSubmission {
    ApprovalSubmission {
        project_id: Some(5),
        environment_id: Some(9),
        required_permission: Permission::ProjectsCreate,
        summary: "Creating project 'shop'".to_string(),
        details: vec![ApprovalDetail::new("Name", "shop")],
        request: held(),
        precondition: None,
    }
}

fn error_code(problem: &Problem) -> Option<&str> {
    problem
        .body
        .get("error_code")
        .and_then(|code| code.as_str())
}

#[tokio::test]
async fn an_allowed_action_passes_and_records_nothing() {
    let harness = harness(SensitiveActionDecision::Allow);
    let auth = session_of(REQUESTER, Role::User);

    let clearance = harness
        .gate
        .require(
            &auth,
            &metadata(),
            None,
            SensitiveAction::CreateProject,
            || panic!("the request is only described when it has to be recorded"),
        )
        .await
        .expect("allowed");

    // Nobody was asked, and the write asks again whether that still holds.
    assert_eq!(clearance.not_asked(), Some("create_project"));
    assert!(harness.approvals.recorded().is_empty());
    assert!(harness.audit.events().is_empty());
    assert_eq!(harness.authorizer.asked().len(), 1);
}

#[tokio::test]
async fn an_action_that_needs_approval_is_recorded_and_answered_403() {
    let harness = harness(SensitiveActionDecision::RequireApproval);
    let auth = session_of(REQUESTER, Role::User);

    let problem = harness
        .gate
        .require(
            &auth,
            &metadata(),
            None,
            SensitiveAction::CreateProject,
            submission,
        )
        .await
        .expect_err("held");

    // Not a success: the change has not run.
    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&problem), Some("APPROVAL_REQUIRED"));
    assert_eq!(problem.body["approval_request_id"], 1);
    assert_eq!(problem.body["action"], "create_project");
    assert!(problem.body["expires_at"]
        .as_str()
        .is_some_and(|expires_at| expires_at.ends_with('Z')));
    assert_eq!(
        problem.body["type"],
        "https://temps.sh/probs/approval-required"
    );

    let recorded = harness.approvals.recorded();
    assert_eq!(recorded.len(), 1);
    let request = &recorded[0];
    assert_eq!(request.action, "create_project");
    assert_eq!(request.requester.kind, ChangeRequesterKind::UserSession);
    assert_eq!(request.requester.user_id, Some(REQUESTER));
    assert_eq!(request.project_id, Some(5));
    assert_eq!(request.environment_id, Some(9));
    assert_eq!(request.required_permission, "projects:create");
    assert_eq!(request.summary, "Creating project 'shop'");
    assert_eq!(request.request, held());

    let events = harness.audit.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation_type, "APPROVAL_REQUESTED");
    assert_eq!(events[0].user_id, Some(REQUESTER));
    assert_eq!(events[0].data["request_id"], 1);
    assert_eq!(events[0].data["action"], "create_project");
    // The audit record names the change; it never carries the held body.
    assert!(!events[0].data.to_string().contains("shop\\\"}"));
    assert!(events[0].data.get("request").is_none());
}

#[tokio::test]
async fn machine_credentials_can_ask_and_are_recorded_as_what_they_are() {
    let api_key = AuthContext::new_api_key(
        user(REQUESTER, false),
        Some(Role::User),
        None,
        "automation".to_string(),
        55,
    );
    let cli_token = AuthContext::new_cli_token(user(REQUESTER, false), Role::User);
    // A session the server holds no row for has nobody to challenge.
    let unpersisted = AuthContext::new_session(user(REQUESTER, false), Role::User);

    for (auth, kind, user_id, credential_id) in [
        (
            api_key,
            ChangeRequesterKind::ApiKey,
            Some(REQUESTER),
            Some(55),
        ),
        (
            cli_token,
            ChangeRequesterKind::CliToken,
            Some(REQUESTER),
            None,
        ),
        (
            unpersisted,
            ChangeRequesterKind::Unattended,
            Some(REQUESTER),
            None,
        ),
    ] {
        let harness = harness(SensitiveActionDecision::RequireApproval);

        let problem = harness
            .gate
            .require(
                &auth,
                &metadata(),
                None,
                SensitiveAction::CreateProject,
                submission,
            )
            .await
            .expect_err("held");

        assert_eq!(error_code(&problem), Some("APPROVAL_REQUIRED"), "{kind:?}");
        let recorded = harness.approvals.recorded();
        assert_eq!(recorded[0].requester.kind, kind);
        assert_eq!(recorded[0].requester.user_id, user_id, "{kind:?}");
        // Compared again when it is approved.
        assert_eq!(
            recorded[0].requester_grant,
            RequesterGrant::of(&auth).to_stored(),
            "{kind:?}"
        );
        assert_eq!(
            recorded[0].requester.credential_id, credential_id,
            "{kind:?}"
        );
    }
}

#[tokio::test]
async fn a_deployment_token_is_refused_rather_than_recorded() {
    // Deployments and workspaces carry deployment tokens in their
    // environment, so nobody could be bound to a request one made.
    let holding = harness(SensitiveActionDecision::RequireApproval);
    let deployment_token = AuthContext::new_deployment_token(
        5,
        None,
        None,
        66,
        "deploy".to_string(),
        vec![temps_entities::deployment_tokens::DeploymentTokenPermission::FullAccess],
    );

    let problem = holding
        .gate
        .require(
            &deployment_token,
            &metadata(),
            None,
            SensitiveAction::CreateProject,
            || panic!("nothing is recorded for a deployment token"),
        )
        .await
        .expect_err("refused");

    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&problem), Some("APPROVAL_NOT_AVAILABLE"));
    assert_eq!(problem.body["action"], "create_project");
    let detail = problem.body["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("API key"), "{detail}");
    assert!(holding.approvals.recorded().is_empty());

    // Allowed actions are unchanged for it.
    let allowing = harness(SensitiveActionDecision::Allow);
    let clearance = allowing
        .gate
        .require(
            &deployment_token,
            &metadata(),
            None,
            SensitiveAction::CreateProject,
            submission,
        )
        .await
        .expect("allowed");
    assert_eq!(clearance.not_asked(), Some("create_project"));
}

#[tokio::test]
async fn an_approved_change_passes_its_gate_once_without_asking_the_policy_again() {
    let harness = harness(SensitiveActionDecision::RequireApproval);
    let auth = session_of(APPROVER, Role::Admin);
    let approved = ApprovedChange::new(41, "create_project".to_string());

    let clearance = harness
        .gate
        .require(
            &auth,
            &metadata(),
            Some(&approved),
            SensitiveAction::CreateProject,
            || panic!("an approved change is not recorded again"),
        )
        .await
        .expect("the approval opens the gate");
    assert_eq!(clearance, Clearance::approved(&approved));
    assert!(approved.was_claimed());
    assert!(harness.authorizer.asked().is_empty());
    assert!(harness.approvals.recorded().is_empty());

    // The same approval does not open a second gate.
    let problem = harness
        .gate
        .require(
            &auth,
            &metadata(),
            Some(&approved),
            SensitiveAction::CreateProject,
            submission,
        )
        .await
        .expect_err("used");
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(error_code(&problem), Some("APPROVED_CHANGE_MISMATCH"));
    assert!(harness.approvals.recorded().is_empty());
}

#[tokio::test]
async fn an_approval_held_against_another_state_than_the_current_one_is_refused() {
    let harness = harness(SensitiveActionDecision::RequireApproval);
    let auth = session_of(APPROVER, Role::Admin);
    let now = |state: &str| {
        let state = state.to_string();
        move || ApprovalSubmission {
            precondition: Some(state),
            ..submission()
        }
    };

    let stale = ApprovedChange::new(41, "create_project".to_string())
        .with_precondition(Some("before".to_string()));
    let problem = harness
        .gate
        .require(
            &auth,
            &metadata(),
            Some(&stale),
            SensitiveAction::CreateProject,
            now("after"),
        )
        .await
        .expect_err("the target changed while the request waited");
    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(error_code(&problem), Some("APPROVED_CHANGE_STALE"));
    assert_eq!(problem.body["action"], "create_project");
    assert!(!stale.was_claimed());

    let current = ApprovedChange::new(42, "create_project".to_string())
        .with_precondition(Some("before".to_string()));
    let clearance = harness
        .gate
        .require(
            &auth,
            &metadata(),
            Some(&current),
            SensitiveAction::CreateProject,
            now("before"),
        )
        .await
        .expect("unchanged since it was held");
    // The write compares the same state once more, on the row it locks.
    assert!(clearance.ensure_current(|| "before".to_string()).is_ok());
    assert!(clearance.ensure_current(|| "after".to_string()).is_err());
    assert!(current.was_claimed());
    assert!(harness.approvals.recorded().is_empty());
}

#[tokio::test]
async fn an_approval_for_one_action_does_not_open_another() {
    let harness = harness(SensitiveActionDecision::Allow);
    let auth = session_of(APPROVER, Role::Admin);
    let approved = ApprovedChange::new(41, "create_project".to_string());

    let problem = harness
        .gate
        .require(
            &auth,
            &metadata(),
            Some(&approved),
            SensitiveAction::ChangeProjectSource { project_id: 5 },
            submission,
        )
        .await
        .expect_err("mismatch");

    assert_eq!(problem.status_code, StatusCode::CONFLICT);
    assert_eq!(error_code(&problem), Some("APPROVED_CHANGE_MISMATCH"));
    assert_eq!(problem.body["action"], "change_project_source");
    assert!(!approved.was_claimed());
}

#[tokio::test]
async fn verification_denial_and_policy_failure_keep_their_responses() {
    let session = session_of(REQUESTER, Role::User);
    let unpersisted = AuthContext::new_session(user(REQUESTER, false), Role::User);
    let ask = |harness: Harness, auth: AuthContext| async move {
        let problem = harness
            .gate
            .require(
                &auth,
                &metadata(),
                None,
                SensitiveAction::CreateProject,
                submission,
            )
            .await
            .expect_err("stopped");
        assert!(harness.approvals.recorded().is_empty());
        problem
    };

    let step_up = SensitiveActionDecision::RequireVerification {
        mfa_setup_required: true,
    };
    let problem = ask(harness(step_up.clone()), session.clone()).await;
    assert_eq!(problem.status_code, StatusCode::PRECONDITION_REQUIRED);
    assert_eq!(error_code(&problem), Some("STEP_UP_REQUIRED"));
    assert_eq!(problem.body["mfa_setup_required"], true);

    // Nobody to challenge: a session is required instead.
    let problem = ask(harness(step_up), unpersisted).await;
    assert_eq!(problem.status_code, StatusCode::UNAUTHORIZED);
    assert_eq!(
        error_code(&problem),
        Some("SENSITIVE_ACTION_SESSION_REQUIRED")
    );

    let denied = SensitiveActionDecision::Deny {
        reason: "machine credentials may not".to_string(),
    };
    let problem = ask(harness(denied), session.clone()).await;
    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&problem), Some("SENSITIVE_ACTION_DENIED"));

    // A policy that cannot be evaluated fails closed.
    let failing = harness_with(
        ScriptedAuthorizer::failing("database unavailable"),
        Arc::new(MemoryApprovals::default()),
    );
    let problem = ask(failing, session).await;
    assert_eq!(problem.status_code, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        error_code(&problem),
        Some("SENSITIVE_ACTION_AUTHORIZATION_FAILED")
    );
    assert!(!format!("{:?}", problem.body).contains("database unavailable"));
}

#[tokio::test]
async fn a_request_that_cannot_be_recorded_does_not_run() {
    for (error, status, code) in [
        (
            (|action| ChangeApprovalError::RequestTooLarge {
                action,
                bytes: 300_000,
                limit: 262_144,
            }) as fn(&'static str) -> ChangeApprovalError,
            StatusCode::PAYLOAD_TOO_LARGE,
            "APPROVAL_REQUEST_TOO_LARGE",
        ),
        (
            |action| ChangeApprovalError::TooManyPending {
                action,
                pending: 20,
                limit: 20,
            },
            StatusCode::TOO_MANY_REQUESTS,
            "APPROVAL_REQUESTS_PENDING_LIMIT",
        ),
        (
            |action| ChangeApprovalError::Storage {
                action,
                reason: "connection lost".to_string(),
            },
            StatusCode::INTERNAL_SERVER_ERROR,
            "APPROVAL_REQUEST_FAILED",
        ),
    ] {
        let harness = harness_with(
            ScriptedAuthorizer::new(SensitiveActionDecision::RequireApproval),
            MemoryApprovals::failing(error),
        );

        let problem = harness
            .gate
            .require(
                &session_of(REQUESTER, Role::User),
                &metadata(),
                None,
                SensitiveAction::CreateProject,
                submission,
            )
            .await
            .expect_err("not recorded");

        assert_eq!(problem.status_code, status, "{code}");
        assert_eq!(error_code(&problem), Some(code));
        assert!(harness.audit.events().is_empty());
    }
}

#[tokio::test]
async fn a_path_that_cannot_be_held_is_refused_while_approval_is_required() {
    let auth = session_of(REQUESTER, Role::User);

    let off = harness(SensitiveActionDecision::Allow);
    let clearance = off
        .gate
        .require_unheld(
            &auth,
            SensitiveAction::CreateProject,
            "Create it with POST /projects.",
        )
        .await
        .expect("allowed while the policy allows it");
    assert_eq!(clearance.not_asked(), Some("create_project"));

    let on = harness(SensitiveActionDecision::RequireApproval);
    let problem = on
        .gate
        .require_unheld(
            &auth,
            SensitiveAction::CreateProject,
            "Create it with POST /projects.",
        )
        .await
        .expect_err("refused");

    assert_eq!(problem.status_code, StatusCode::FORBIDDEN);
    assert_eq!(error_code(&problem), Some("APPROVAL_NOT_AVAILABLE"));
    assert!(problem.body["detail"]
        .as_str()
        .is_some_and(|detail| detail.contains("Create it with POST /projects.")));
    // Refused, not queued: there is nothing to approve.
    assert!(on.approvals.recorded().is_empty());
}

#[tokio::test]
async fn allows_clears_only_an_outright_allow() {
    let auth = session_of(REQUESTER, Role::User);
    let action = SensitiveAction::ChangeProjectSource { project_id: 5 };

    assert!(harness(SensitiveActionDecision::Allow)
        .gate
        .allows(&auth, &action)
        .await
        .is_some());
    for decision in [
        SensitiveActionDecision::RequireApproval,
        SensitiveActionDecision::RequireVerification {
            mfa_setup_required: false,
        },
        SensitiveActionDecision::Deny {
            reason: "no".to_string(),
        },
    ] {
        assert!(harness(decision)
            .gate
            .allows(&auth, &action)
            .await
            .is_none());
    }
    let failing = harness_with(
        ScriptedAuthorizer::failing("database unavailable"),
        Arc::new(MemoryApprovals::default()),
    );
    assert!(failing.gate.allows(&auth, &action).await.is_none());
}

// -- extractors --------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct Rename {
    name: String,
}

async fn plain(Json(body): Json<Rename>) -> String {
    body.name
}

async fn holding(HeldJson { value, request }: HeldJson<Rename>) -> String {
    format!(
        "{}|{}|{}|{}",
        value.name,
        request.method,
        request.uri,
        String::from_utf8_lossy(&request.body)
    )
}

async fn send(router: Router, request: Request) -> (StatusCode, String) {
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    (status, String::from_utf8_lossy(&body).to_string())
}

fn json_request(uri: &str, content_type: Option<&str>, body: &'static str) -> Request {
    let mut builder = Request::builder().method(Method::POST).uri(uri);
    if let Some(content_type) = content_type {
        builder = builder.header(axum::http::header::CONTENT_TYPE, content_type);
    }
    builder.body(Body::from(body)).expect("a valid request")
}

#[tokio::test]
async fn a_held_body_is_the_bytes_that_arrived_with_the_path_the_router_saw() {
    // Nested the way the API is, so the handler's own URI has lost `/api`.
    let router = Router::new().nest("/api", Router::new().route("/things", post(holding)));

    let (status, body) = send(
        router,
        json_request(
            "/api/things?dry_run=false",
            Some("application/json"),
            r#"{ "name" : "shop",  "extra": 1 }"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"shop|POST|/api/things?dry_run=false|{ "name" : "shop",  "extra": 1 }"#
    );
}

#[tokio::test]
async fn a_held_body_is_rejected_exactly_as_a_plain_json_body_is() {
    let router = || {
        Router::new()
            .route("/plain", post(plain))
            .route("/held", post(holding))
    };
    for (content_type, body) in [
        // Not JSON at all.
        (Some("application/json"), "{not json"),
        // JSON of the wrong shape.
        (Some("application/json"), r#"{"name": 5}"#),
        (Some("application/json"), r#"{}"#),
        // No, or the wrong, content type.
        (None, r#"{"name":"shop"}"#),
        (Some("text/plain"), r#"{"name":"shop"}"#),
    ] {
        let expected = send(router(), json_request("/plain", content_type, body)).await;
        let held = send(router(), json_request("/held", content_type, body)).await;
        assert_eq!(held, expected, "{content_type:?} {body}");
        assert!(expected.0.is_client_error());
    }
}

// -- what was approved is what runs ------------------------------------------

/// A gated handler and what it changed.
struct RenameState {
    gate: ApprovalGate,
    applied: Mutex<Vec<(i32, String)>>,
}

async fn rename(
    State(state): State<Arc<RenameState>>,
    RequireAuth(auth): RequireAuth,
    approved: Option<Extension<ApprovedChange>>,
    HeldJson { value, request }: HeldJson<Rename>,
) -> Result<StatusCode, Problem> {
    let _: Clearance = state
        .gate
        .require(
            &auth,
            &metadata(),
            approved.as_deref(),
            SensitiveAction::ChangeProjectSource { project_id: 5 },
            || ApprovalSubmission {
                project_id: Some(5),
                environment_id: None,
                required_permission: Permission::ProjectsWrite,
                summary: format!("Renaming to '{}'", value.name),
                details: Vec::new(),
                request,
                precondition: None,
            },
        )
        .await?;
    state
        .applied
        .lock()
        .expect("state lock")
        .push((auth.user_id(), value.name));
    Ok(StatusCode::NO_CONTENT)
}

fn as_user(auth: AuthContext, body: &'static str) -> Request {
    let mut request = Request::builder()
        .method(Method::PUT)
        .uri("/api/projects/5/name")
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .expect("a valid request");
    request.extensions_mut().insert(auth);
    request
}

#[tokio::test]
async fn an_approved_request_runs_with_its_stored_parameters_not_later_ones() {
    let harness = harness(SensitiveActionDecision::RequireApproval);
    let state = Arc::new(RenameState {
        gate: harness.gate.clone(),
        applied: Mutex::new(Vec::new()),
    });
    let router = Router::new().nest(
        "/api",
        Router::new()
            .route("/projects/{id}/name", put(rename))
            .with_state(state.clone()),
    );
    let requester = session_of(REQUESTER, Role::User);

    // The requester asks for one change, then for a different one.
    let (status, first) = send(
        router.clone(),
        as_user(requester.clone(), r#"{"name":"reviewed"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{first}");
    let (status, _) = send(
        router.clone(),
        as_user(requester, r#"{"name":"swapped-later"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(
        state.applied.lock().expect("state lock").is_empty(),
        "nothing runs before an approval"
    );

    // A second person approves the first request: it runs as it was stored.
    let recorded = harness.approvals.recorded();
    assert_eq!(recorded.len(), 2);
    let outcome = run_approved_request(
        router.clone(),
        &recorded[0].request,
        session_of(APPROVER, Role::Admin),
        ApprovedChange::new(1, recorded[0].action.to_string()),
    )
    .await;

    assert_eq!(
        outcome.status,
        Some(StatusCode::NO_CONTENT),
        "{:?}",
        outcome.error
    );
    assert_eq!(
        *state.applied.lock().expect("state lock"),
        vec![(APPROVER, "reviewed".to_string())],
        "the approved request ran under the approver, with what was approved"
    );
    // Running it did not ask for another approval.
    assert_eq!(harness.approvals.recorded().len(), 2);
}

#[tokio::test]
async fn a_client_cannot_supply_the_approval_itself() {
    // The approval travels as a request extension set by the server; nothing
    // a client sends (a header, a body field) becomes one.
    let harness = harness(SensitiveActionDecision::RequireApproval);
    let state = Arc::new(RenameState {
        gate: harness.gate.clone(),
        applied: Mutex::new(Vec::new()),
    });
    let router = Router::new().nest(
        "/api",
        Router::new()
            .route("/projects/{id}/name", put(rename))
            .with_state(state.clone()),
    );
    let mut request = as_user(
        session_of(REQUESTER, Role::User),
        r#"{"name":"mine","approved":true,"approval_request_id":1}"#,
    );
    request.headers_mut().insert(
        "x-approved-change",
        axum::http::HeaderValue::from_static("1"),
    );

    let (status, _) = send(router, request).await;

    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(state.applied.lock().expect("state lock").is_empty());
}
