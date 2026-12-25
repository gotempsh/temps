// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use axum::{
    extract::{DefaultBodyLimit, Query, State},
    http::{HeaderMap, StatusCode},
    response::Redirect,
    routing::post,
    Extension, Router,
};
use bytes::Bytes;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use temps_core::detached_write::run_to_completion;
use temps_core::problemdetails::{new as problem_new, Problem};
use temps_core::RequestMetadata;
use tracing::{error, info, warn};
use utoipa::ToSchema;

use super::connection_audit::{callback_context, record_connection_change, stored_tokens};
use super::types::GitAppState as AppState;

pub fn configure_routes() -> Router<Arc<AppState>> {
    Router::new()
        // GitLab OAuth callback endpoint. This is a cross-site redirect target
        // and MUST NOT require caller auth: the browser won't carry our API
        // bearer token. The caller identity is recovered from the server-issued
        // `state` param (see GitProviderManager::consume_oauth_state).
        .route(
            "/webhook/git/gitlab/auth",
            axum::routing::get(gitlab_oauth_callback),
        )
}

/// The server-to-server event receiver GitLab delivers webhooks to.
/// Authenticated by the project's signing token before any event is
/// processed, so it needs no session and is mounted on the public router.
pub fn configure_public_routes() -> Router<Arc<AppState>> {
    Router::new().route(
        "/webhook/git/gitlab/events",
        post(gitlab_webhook_events).layer(DefaultBodyLimit::max(super::PROVIDER_EVENT_BODY_LIMIT)),
    )
}

// ── Token verification helpers ─────────────────────────────────────────────

/// Pure guard: returns the stored (encrypted) signing token when one is
/// present, `None` (reject) when it is absent.
///
/// Extracted as a pure sync function so the security decision is directly
/// unit-testable without needing a live `AppState`.
///
/// # Security rationale
///
/// Projects with `gitlab_webhook_signing_token = NULL` have never had a
/// signed webhook configured (pre-feature legacy rows) or had their token
/// erased. Accepting unsigned payloads would let any internet actor forge
/// GitLab push events and trigger arbitrary deployments. Operators must
/// re-enroll by recreating the webhook in GitLab, which issues a fresh token.
///
/// An empty or whitespace-only stored value is treated exactly like `NULL`:
/// it can never be a real `whsec_` secret, and letting it through would
/// leave the decision to an HMAC computed under whatever key an empty value
/// decrypts/derives to.
pub(crate) fn stored_signing_token(stored_token: Option<&str>) -> Option<&str> {
    stored_token.filter(|t| !t.trim().is_empty())
}

#[cfg(test)]
pub(crate) fn project_has_signing_token(stored_token: Option<&str>) -> bool {
    stored_signing_token(stored_token).is_some()
}

/// Verify that an incoming GitLab webhook request is signed with the token
/// stored for `project`.
///
/// Returns `false` immediately when no usable signing token is stored (see
/// [`stored_signing_token`]), then decrypts and HMAC-validates. A token that
/// decrypts to an empty / whitespace-only plaintext is rejected as absent.
///
/// Timestamp freshness (replay protection) is checked by the caller once per
/// delivery, before any per-project work.
pub(crate) async fn verify_gitlab_webhook_token(
    project: &temps_entities::projects::Model,
    body: &[u8],
    webhook_signature: Option<&str>,
    webhook_id: &str,
    webhook_timestamp: &str,
    state: &AppState,
) -> bool {
    let Some(encrypted) = stored_signing_token(project.gitlab_webhook_signing_token.as_deref())
    else {
        // SECURITY: reject webhooks for projects with no stored signing
        // token. Operators must re-enroll legacy projects by recreating
        // the GitLab webhook (which will trigger token issuance) before
        // automatic deployments will resume. We will NOT accept unsigned
        // payloads — anyone on the internet could forge push events.
        warn!(
            "GitLab project {} has no stored signing token — webhook rejected. \
             Re-enroll the webhook in GitLab to issue a signing token.",
            project.id
        );
        return false;
    };

    let plaintext = match state.git_provider_manager.decrypt_token(encrypted).await {
        Ok(plaintext) => plaintext,
        Err(e) => {
            warn!(
                "Failed to decrypt signing token for project {}: {}",
                project.id, e
            );
            return false;
        }
    };

    if plaintext.trim().is_empty() {
        warn!(
            "GitLab project {} has an empty signing token — webhook rejected. \
             Re-enroll the webhook in GitLab to issue a signing token.",
            project.id
        );
        return false;
    }

    match webhook_signature {
        // Standard-Webhooks HMAC: signs "{webhook-id}.{timestamp}.{body}"
        // with the 32-byte key derived from the whsec_ token.
        Some(sig) => crate::services::gitlab_webhook::verify_gitlab_signature(
            body,
            sig,
            webhook_id,
            webhook_timestamp,
            &plaintext,
        ),
        // No webhook-signature header — reject. Legacy X-Gitlab-Token is
        // intentionally not supported.
        None => false,
    }
}

/// Current Unix time in seconds, or `None` if the system clock is before the
/// epoch (in which case freshness cannot be established and the delivery is
/// rejected).
fn unix_now_secs() -> Option<i64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_secs()).ok())
}

// ── GitLab webhook event receiver ─────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub struct GitLabWebhookResponse {
    message: String,
}

/// Receive GitLab push/tag events and trigger Temps deployment pipelines.
///
/// GitLab signs each delivery with HMAC-SHA256 of the raw body using the
/// `signing_token` configured on the webhook. The signature is sent in
/// `webhook-signature: v1,{base64}`. The legacy plaintext `X-Gitlab-Token`
/// header is intentionally NOT supported — it's deprecated and not
/// recommended by GitLab.
///
/// For each Temps project that has a matching `repo_owner/repo_name` *and*
/// whose stored signing token validates the HMAC, we queue a `GitPushEventJob`
/// via the same code path as the GitHub handler.
async fn gitlab_webhook_events(
    headers: HeaderMap,
    State(state): State<Arc<AppState>>,
    body: Bytes,
) -> Result<axum::Json<GitLabWebhookResponse>, Problem> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
    use temps_entities::projects;

    let event_type = headers
        .get("X-Gitlab-Event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("unknown");

    // GitLab signs each delivery using Standard-Webhooks-style HMAC-SHA256:
    // the signed message is "{webhook-id}.{webhook-timestamp}.{body}" and the
    // signature lands in `webhook-signature: v1,{base64}`. The legacy
    // plaintext `X-Gitlab-Token` is not supported.
    //
    // Axum lowercases all header names, so the lowercase forms are the
    // canonical lookups even though GitLab capitalises them as
    // `Webhook-Signature` / `Webhook-Id` / `Webhook-Timestamp`.
    let webhook_signature_header = headers
        .get("webhook-signature")
        .and_then(|v| v.to_str().ok());
    let webhook_id_header = headers
        .get("webhook-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let webhook_timestamp_header = headers
        .get("webhook-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    info!("Received GitLab webhook event: {}", event_type);

    // Replay protection: the timestamp is part of the signed message, so a
    // fresh timestamp plus a valid signature proves the delivery was signed
    // recently. Reject stale/missing/malformed values before any DB or HMAC
    // work — a captured delivery must not be replayable to re-trigger deploys.
    let timestamp_fresh = unix_now_secs().is_some_and(|now| {
        crate::services::gitlab_webhook::webhook_timestamp_within_tolerance(
            webhook_timestamp_header,
            now,
        )
    });
    if !timestamp_fresh {
        warn!(
            "GitLab webhook rejected: webhook-timestamp {:?} is missing, malformed, \
             or more than {}s from the server clock (event: {}, webhook-id: {:?})",
            webhook_timestamp_header,
            crate::services::gitlab_webhook::GITLAB_WEBHOOK_TIMESTAMP_TOLERANCE_SECS,
            event_type,
            webhook_id_header
        );
        return Ok(axum::Json(GitLabWebhookResponse {
            message: "Stale or missing webhook timestamp".to_string(),
        }));
    }

    // Parse the payload to get project owner / name and the pushed ref.
    let payload: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse GitLab webhook payload: {}", e);
            return Err(problem_new(StatusCode::BAD_REQUEST)
                .with_title("Invalid Payload")
                .with_detail("GitLab webhook body is not valid JSON"));
        }
    };

    // GitLab puts the repo path in `project.path_with_namespace`
    // (e.g. "group/my-repo") and the namespace in `project.namespace`.
    // We decompose owner / name from the full path.
    let path_with_namespace = payload
        .get("project")
        .and_then(|p| p.get("path_with_namespace"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let (repo_owner, repo_name) = match path_with_namespace.rsplit_once('/') {
        Some((owner, name)) => (owner, name),
        None => {
            warn!("GitLab webhook missing project.path_with_namespace, skipping");
            return Ok(axum::Json(GitLabWebhookResponse {
                message: "No matching project found".to_string(),
            }));
        }
    };

    let git_ref = payload.get("ref").and_then(|v| v.as_str()).unwrap_or("");

    let branch = super::branch_from_ref(git_ref, false);

    let tag = git_ref.strip_prefix("refs/tags/").map(str::to_owned);

    let commit = pushed_commit(&payload);

    // Find all Temps projects matching this repo.
    let matching_projects = match projects::Entity::find()
        .filter(projects::Column::RepoOwner.eq(repo_owner))
        .filter(projects::Column::RepoName.eq(repo_name))
        .all(state.git_provider_manager.db())
        .await
    {
        Ok(ps) => ps,
        Err(e) => {
            error!("DB error looking up projects for GitLab push: {}", e);
            return Ok(axum::Json(GitLabWebhookResponse {
                message: "processed".to_string(),
            }));
        }
    };

    if matching_projects.is_empty() {
        warn!(
            "No Temps projects found for GitLab repo {}/{}, ignoring event",
            repo_owner, repo_name
        );
        return Ok(axum::Json(GitLabWebhookResponse {
            message: "No matching project found".to_string(),
        }));
    }

    // Validate the signing token against EACH project and keep only those
    // whose own token validated. A project's signing token authorises
    // deliveries for that project alone: several Temps projects may point at
    // the same GitLab path (each with its own webhook + token), and a valid
    // signature under one project's token must not trigger deployments of
    // the others.
    let mut authorized_projects: Vec<projects::Model> = Vec::new();

    for project in matching_projects {
        let token_valid = verify_gitlab_webhook_token(
            &project,
            &body,
            webhook_signature_header,
            webhook_id_header,
            webhook_timestamp_header,
            &state,
        )
        .await;

        if token_valid {
            authorized_projects.push(project);
        } else {
            warn!(
                "GitLab webhook signature mismatch for project {}, skipping",
                project.id
            );
        }
    }

    if authorized_projects.is_empty() {
        warn!(
            "No matching GitLab project with valid signature for {}/{}, ignoring",
            repo_owner, repo_name
        );
        return Ok(axum::Json(GitLabWebhookResponse {
            message: "Signature validation failed".to_string(),
        }));
    }

    let authorized_ids: Vec<i32> = authorized_projects.iter().map(|p| p.id).collect();

    if event_type == "Merge Request Hook" {
        let queued = match closed_merge_request(&payload) {
            Some((branch, reason)) => state
                .git_provider_manager
                .handle_branch_closed_for_projects(branch, reason, authorized_projects)
                .await
                .unwrap_or_else(|e| {
                    error!(
                        "Failed to queue preview teardown for GitLab merge request on {}/{} (projects {:?}): {:?}",
                        repo_owner, repo_name, authorized_ids, e
                    );
                    0
                }),
            None => 0,
        };
        return Ok(axum::Json(GitLabWebhookResponse {
            message: format!("Queued preview teardown for {queued} project(s)"),
        }));
    }

    // Dispatch only to the projects that authenticated this delivery. Do NOT
    // use `handle_push_event(owner, repo, ..)`, which re-queries and deploys
    // every project sharing the repository path.
    let commits = pushed_commit_messages(&payload);
    let triggered = match state
        .git_provider_manager
        .handle_push_event_for_projects_with_commits(
            branch.clone(),
            tag.clone(),
            commit.clone(),
            authorized_projects,
            commits,
        )
        .await
    {
        Ok(n) => n,
        Err(e) => {
            error!(
                "Failed to handle GitLab push event for {}/{} (projects {:?}): {:?}",
                repo_owner, repo_name, authorized_ids, e
            );
            0
        }
    };

    info!(
        "GitLab webhook event processed: {} project(s) queued for {}/{} (authorized projects {:?})",
        triggered, repo_owner, repo_name, authorized_ids
    );

    Ok(axum::Json(GitLabWebhookResponse {
        message: format!("Processed {} project(s)", triggered),
    }))
}

/// Handle GitLab OAuth callback
async fn gitlab_oauth_callback(
    State(state): State<Arc<AppState>>,
    metadata: Option<Extension<RequestMetadata>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Redirect, Problem> {
    if let Some(url) = state
        .git_provider_manager
        .reauthorization_redirect(
            params.get("state").map(String::as_str).unwrap_or_default(),
            None,
            params.get("code").map(String::as_str),
        )
        .await?
    {
        return Ok(Redirect::to(&url));
    }
    // Extract OAuth parameters
    let code = params
        .get("code")
        .ok_or_else(|| {
            problem_new(StatusCode::BAD_REQUEST)
                .with_title("Missing Authorization Code")
                .with_detail("The 'code' parameter is required for GitLab OAuth callback")
        })?
        .clone();

    let oauth_state = params.get("state").cloned().ok_or_else(|| {
        problem_new(StatusCode::BAD_REQUEST)
            .with_title("Missing OAuth State")
            .with_detail("The 'state' parameter is required for GitLab OAuth callback")
    })?;

    // Recover the user + provider that started this flow. This replaces the
    // RequireAuth extractor we'd use on a normal endpoint.
    let (user_id, provider_id) = state
        .git_provider_manager
        .consume_oauth_state(&oauth_state)
        .await?;

    // Handle the OAuth callback
    let context = callback_context(
        user_id,
        metadata.as_ref().map(|Extension(metadata)| metadata),
    );
    let operation = format!("connect git provider {provider_id}");
    let task_state = state.clone();
    let connection = run_to_completion(operation, async move {
        let connection = task_state
            .git_provider_manager
            .handle_oauth_callback(
                provider_id,
                code,
                oauth_state,
                user_id,
                None, // host_override - not needed as we use external_url from config
            )
            .await
            .map_err(Problem::from)?;
        record_connection_change(
            &task_state,
            context,
            "GIT_CONNECTION_CREATED",
            &connection,
            stored_tokens(&connection),
        )
        .await;
        Ok(connection)
    })
    .await?;

    info!(
        "Successfully created GitLab connection for user {} with account {}",
        user_id, connection.account_name
    );

    // Get external URL from config for redirect
    let external_url = state
        .config_service
        .get_setting("external_url")
        .await
        .unwrap_or(None)
        .unwrap_or_else(|| "http://localhost:3000".to_string());

    // Redirect to the git provider page with success status
    let redirect_url = format!(
        "{}/git-providers/{}?status=connected",
        external_url, provider_id
    );

    Ok(Redirect::to(&redirect_url))
}

/// The commits of a push delivery with their messages, for "Fixes APP-12";
/// an entry without an `id` is skipped.
fn pushed_commit_messages(payload: &serde_json::Value) -> Vec<temps_core::PushedCommit> {
    super::github::pushed_commits(
        payload
            .get("commits")
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter_map(|commit| {
                let sha = commit.get("id")?.as_str()?.to_string();
                let message = commit
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or_default()
                    .to_string();
                Some((sha, message))
            }),
    )
}

/// The commit a push delivery names. A deleted branch or tag has a null
/// `checkout_sha` and no commits; its `after` is then the all-zeros SHA,
/// which marks the deletion downstream. Any other `after` is not used: a tag
/// whose target is not a commit also has a null `checkout_sha`, and its
/// non-zero `after` names nothing to deploy.
fn pushed_commit(payload: &serde_json::Value) -> String {
    let field = |name: &str| payload.get(name).and_then(|v| v.as_str());
    field("checkout_sha")
        .or_else(|| {
            payload
                .get("commits")
                .and_then(|cs| cs.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("id"))
                .and_then(|v| v.as_str())
        })
        .or_else(|| {
            field("after").filter(|sha| {
                crate::services::git_provider_manager::GitProviderManager::is_ref_deletion(sha)
            })
        })
        .unwrap_or("")
        .to_string()
}

/// The source branch of a merge request this delivery reports as closed or
/// merged, and which of the two. `None` for any other event, and for a merge
/// request from a fork: its branch lives in another project, so a same-named
/// preview here belongs to a branch of this project, not to it.
fn closed_merge_request(
    payload: &serde_json::Value,
) -> Option<(String, temps_core::PreviewBranchCloseReason)> {
    let attributes = payload.get("object_attributes")?;
    let source_project = attributes.get("source_project_id")?.as_i64()?;
    let target_project = attributes.get("target_project_id")?.as_i64()?;
    if source_project != target_project {
        return None;
    }

    let number = attributes.get("iid")?.as_i64()?;
    let reason = match attributes.get("action")?.as_str()? {
        "close" => temps_core::PreviewBranchCloseReason::PullRequestClosed { number },
        "merge" => temps_core::PreviewBranchCloseReason::PullRequestMerged { number },
        _ => return None,
    };
    let branch = attributes.get("source_branch")?.as_str()?;
    Some((branch.to_string(), reason))
}

#[cfg(test)]
mod tests {
    #[test]
    fn branch_refs_preserve_embedded_prefixes() {
        for (input, expected) in [
            (
                "refs/heads/feat/refs/heads/victim",
                Some("feat/refs/heads/victim"),
            ),
            ("refs/heads/x", Some("x")),
            ("refs/heads/feat/topic", Some("feat/topic")),
            ("refs/tags/release", None),
        ] {
            assert_eq!(
                super::super::branch_from_ref(input, false).as_deref(),
                expected
            );
        }
        assert_eq!(
            super::super::branch_from_ref("feat/topic", false).as_deref(),
            None
        );
    }

    // Smoke-tests for the helpers from the handler perspective. Detailed
    // crypto edge-cases live in `services::gitlab_webhook::tests`.

    use super::{project_has_signing_token, stored_signing_token};

    /// Build a valid `v1,{base64}` Standard-Webhooks signature for a given
    /// payload + headers + signing token.
    fn make_sig(payload: &[u8], webhook_id: &str, ts: &str, signing_token: &str) -> String {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        use hmac::{Hmac, KeyInit, Mac};
        use sha2::Sha256;
        let key = STANDARD
            .decode(signing_token.strip_prefix("whsec_").expect("whsec_ prefix"))
            .expect("base64 key");
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).unwrap();
        let mut msg: Vec<u8> = Vec::new();
        msg.extend_from_slice(webhook_id.as_bytes());
        msg.push(b'.');
        msg.extend_from_slice(ts.as_bytes());
        msg.push(b'.');
        msg.extend_from_slice(payload);
        mac.update(&msg);
        format!("v1,{}", STANDARD.encode(mac.finalize().into_bytes()))
    }

    fn test_token() -> String {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        format!("whsec_{}", STANDARD.encode([0u8; 32]))
    }

    // ── project_has_signing_token (None => false security gate) ──────────

    /// A project with no stored signing token must ALWAYS be rejected.
    /// This is the critical fix for CVE-class: "None => true" allowed
    /// unauthenticated actors to forge GitLab push events for legacy projects.
    #[test]
    fn test_none_stored_token_is_rejected() {
        assert!(
            !project_has_signing_token(None),
            "projects with NULL signing token must be rejected — \
             accepting unsigned webhooks allows forged push events"
        );
    }

    /// A project with a stored signing token passes the guard (token
    /// decryption and HMAC verification are done in a subsequent step).
    #[test]
    fn test_some_stored_token_passes_guard() {
        assert!(
            project_has_signing_token(Some("whsec_AAAA")),
            "projects with a stored signing token should pass the presence guard"
        );
    }

    /// An empty or whitespace-only stored token is treated as absent: it can
    /// never be a real `whsec_` secret, so it must not reach the HMAC step.
    #[test]
    fn test_empty_or_whitespace_token_is_rejected() {
        for blank in ["", " ", "\t", "\n  \r"] {
            assert!(
                !project_has_signing_token(Some(blank)),
                "blank stored token {:?} must be treated as absent",
                blank
            );
            assert_eq!(stored_signing_token(Some(blank)), None);
        }
    }

    #[test]
    fn test_stored_signing_token_returns_real_value_unchanged() {
        assert_eq!(stored_signing_token(Some("enc:abc")), Some("enc:abc"));
        assert_eq!(stored_signing_token(None), None);
    }

    // ── HMAC verification (existing tests, unchanged) ─────────────────────

    #[test]
    fn test_verify_hmac_signature_via_service_helper() {
        use crate::services::gitlab_webhook::verify_gitlab_signature;

        let token = test_token();
        let payload = b"push event body does not matter";
        let header = make_sig(payload, "wh_a", "1700000000", &token);

        assert!(
            verify_gitlab_signature(payload, &header, "wh_a", "1700000000", &token),
            "correct HMAC header must pass"
        );
        assert!(
            !verify_gitlab_signature(b"different body", &header, "wh_a", "1700000000", &token),
            "HMAC computed over different body must fail"
        );
        assert!(
            !verify_gitlab_signature(payload, &header, "wh_a", "1700000099", &token),
            "different timestamp must fail"
        );
    }

    #[test]
    fn test_generate_signing_token_via_service_helper() {
        use crate::services::gitlab_webhook::generate_signing_token;
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        let tok = generate_signing_token().unwrap();
        assert!(tok.starts_with("whsec_"));
        let decoded = STANDARD
            .decode(tok.strip_prefix("whsec_").unwrap())
            .expect("valid base64");
        assert_eq!(decoded.len(), 32);
    }

    fn merge_request_hook(action: &str, source_project_id: i64) -> serde_json::Value {
        serde_json::json!({
            "object_kind": "merge_request",
            "object_attributes": {
                "iid": 8,
                "action": action,
                "source_branch": "feature/login",
                "target_branch": "main",
                "source_project_id": source_project_id,
                "target_project_id": 100
            }
        })
    }

    #[test]
    fn closed_and_merged_merge_requests_retire_their_branch() {
        assert_eq!(
            super::closed_merge_request(&merge_request_hook("close", 100)),
            Some((
                "feature/login".to_string(),
                temps_core::PreviewBranchCloseReason::PullRequestClosed { number: 8 }
            ))
        );
        assert_eq!(
            super::closed_merge_request(&merge_request_hook("merge", 100)),
            Some((
                "feature/login".to_string(),
                temps_core::PreviewBranchCloseReason::PullRequestMerged { number: 8 }
            ))
        );
    }

    #[test]
    fn other_merge_request_actions_and_forks_retire_nothing() {
        for action in ["open", "update", "reopen", "approved"] {
            assert_eq!(
                super::closed_merge_request(&merge_request_hook(action, 100)),
                None
            );
        }
        assert_eq!(
            super::closed_merge_request(&merge_request_hook("merge", 200)),
            None
        );
        assert_eq!(super::closed_merge_request(&serde_json::json!({})), None);
    }

    #[test]
    fn a_push_carries_its_commit_messages() {
        let push = serde_json::json!({
            "commits": [
                { "id": "abc123", "message": "Fixes SHOP-4\n" },
                { "message": "no id" },
                { "id": "def456" }
            ]
        });
        let commits = super::pushed_commit_messages(&push);
        assert_eq!(
            commits,
            vec![
                temps_core::PushedCommit {
                    sha: "abc123".into(),
                    message: "Fixes SHOP-4\n".into()
                },
                temps_core::PushedCommit {
                    sha: "def456".into(),
                    message: String::new()
                },
            ]
        );
        assert!(super::pushed_commit_messages(&serde_json::json!({})).is_empty());
    }

    #[test]
    fn a_deleted_branch_push_reports_the_null_sha() {
        let deletion = serde_json::json!({
            "ref": "refs/heads/feature/login",
            "before": "abc123",
            "after": "0000000000000000000000000000000000000000",
            "checkout_sha": null,
            "commits": []
        });
        assert_eq!(
            super::pushed_commit(&deletion),
            "0000000000000000000000000000000000000000"
        );

        let push = serde_json::json!({
            "after": "def456",
            "checkout_sha": "def456",
            "commits": [{ "id": "def456" }]
        });
        assert_eq!(super::pushed_commit(&push), "def456");

        // A tag on a non-commit object: no checkout_sha, a non-zero `after`.
        let annotated = serde_json::json!({
            "ref": "refs/tags/v1.0.0",
            "after": "abc999",
            "checkout_sha": null,
            "commits": []
        });
        assert_eq!(super::pushed_commit(&annotated), "");
        assert_eq!(super::pushed_commit(&serde_json::json!({})), "");
    }
}

#[cfg(test)]
mod refusal_tests {
    use sea_orm::{DatabaseBackend, MockDatabase};
    use temps_core::{GateDecision, WorkloadSource, WorkloadSourceScope, WorkloadSources};

    use super::*;

    /// Whoever comes back from GitLab is told that git is off, as before they
    /// went there, and not that the server failed.
    #[tokio::test]
    async fn a_callback_that_a_plugin_refuses_is_a_422_with_its_reason() {
        let started = temps_entities::oauth_states::Model {
            id: 1,
            state: "test-state".to_string(),
            user_id: 5,
            provider_id: 7,
            connection_id: None,
            callback_base_url: None,
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(15),
        };
        let database =
            MockDatabase::new(DatabaseBackend::Postgres).append_query_results([[started]]);
        let mut state =
            Arc::unwrap_or_clone(crate::handlers::public_route_tests::state_over(database));
        state.git_provider_manager = Arc::new(
            state
                .git_provider_manager
                .as_ref()
                .clone()
                .with_workload_sources(WorkloadSources::gated_by(Arc::new(
                    |_: WorkloadSourceScope, _: &[WorkloadSource]| GateDecision::Block {
                        reason: "Git is off".to_string(),
                    },
                ))),
        );
        let problem = gitlab_oauth_callback(
            State(Arc::new(state)),
            None,
            Query(HashMap::from([
                ("code".to_string(), "example-code".to_string()),
                ("state".to_string(), "test-state".to_string()),
            ])),
        )
        .await
        .expect_err("must be refused");
        assert_eq!(problem.status_code, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(problem.body["detail"], "Git is off");
    }
}
