// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Whoever configures an identity provider decides who signs in as whom, so
//! no administrator does it alone while approvals are on.

use axum::http::StatusCode;
use chrono::Utc;
use sea_orm::{DatabaseBackend, MockDatabase};
use serde_json::json;
use temps_core::{ApprovedChange, SensitiveActionDecision};
use temps_entities::{oidc_providers, oidc_role_mappings};

use crate::approvals::test_support::{read_json, session_of, user, GatedRoutes};
use crate::context::AuthContext;
use crate::permissions::Role;

const ADMIN: i32 = 7;

fn provider() -> oidc_providers::Model {
    let at = chrono::DateTime::from_timestamp(1_700_000_000, 0).expect("a valid time");
    oidc_providers::Model {
        id: 2,
        name: "Corporate".to_string(),
        issuer_url: "https://login.example.com".to_string(),
        client_id: "temps".to_string(),
        client_secret_encrypted: "sealed".to_string(),
        scopes: "openid profile email".to_string(),
        jit_provisioning: false,
        enabled: true,
        template: "generic".to_string(),
        group_claim: "groups".to_string(),
        role_claim: "roles".to_string(),
        default_role: "user".to_string(),
        trust_idp_email: false,
        managed_by_cloud: false,
        admin_only_role_required: false,
        confirm_privileged_roles: false,
        cloud_sessions_confirmed_at: None,
        created_at: at,
        updated_at: at,
    }
}

fn mapping() -> oidc_role_mappings::Model {
    oidc_role_mappings::Model {
        id: 5,
        provider_id: 2,
        priority: 10,
        idp_group: "contractors".to_string(),
        role: "user".to_string(),
        created_at: Utc::now(),
    }
}

fn mock() -> MockDatabase {
    MockDatabase::new(DatabaseBackend::Postgres)
}

fn gated(db: MockDatabase) -> GatedRoutes {
    GatedRoutes::new(
        crate::oidc_handler::configure_oidc_routes(),
        db,
        SensitiveActionDecision::RequireApproval,
    )
}

fn administrators_key() -> AuthContext {
    AuthContext::new_api_key(
        user(ADMIN, true),
        Some(Role::Admin),
        None,
        "automation".to_string(),
        5,
    )
}

#[tokio::test]
async fn every_change_to_who_may_sign_in_waits_for_a_second_person() {
    let cases = [
        (
            "POST",
            "/admin/oidc/providers",
            Some(json!({
                "name": "Mine",
                "issuer_url": "https://idp.example.net",
                "client_id": "temps",
                "client_secret": "s3cret-value",
                "default_role": "admin",
            })),
            "create_oidc_provider",
            "users:manage",
            mock(),
        ),
        (
            "PATCH",
            "/admin/oidc/providers/2",
            Some(json!({ "default_role": "admin", "client_secret": "s3cret-value" })),
            "update_oidc_provider",
            "settings:write",
            mock().append_query_results([vec![provider()]]),
        ),
        (
            "POST",
            "/admin/oidc/providers/2/role-mappings",
            Some(json!({ "idp_group": "everyone", "role": "admin", "priority": 1 })),
            "create_oidc_role_mapping",
            "users:manage",
            mock().append_query_results([vec![provider()]]),
        ),
        (
            "DELETE",
            "/admin/oidc/role-mappings/5",
            None,
            "delete_oidc_role_mapping",
            "users:manage",
            mock()
                .append_query_results([vec![mapping()]])
                .append_query_results([vec![provider()]]),
        ),
    ];
    for (method, uri, body, action, permission, db) in cases {
        let app = gated(db);

        let (status, problem) = read_json(
            app.send(method, uri, administrators_key(), None, body)
                .await,
        )
        .await;

        assert_eq!(status, StatusCode::FORBIDDEN, "{action}: {problem}");
        assert_eq!(problem["error_code"], "APPROVAL_REQUIRED", "{action}");
        let held = app.held.recorded();
        assert_eq!(held.len(), 1, "{action}");
        assert_eq!(held[0].action, action);
        assert_eq!(held[0].required_permission, permission, "{action}");
        // The approver is told a secret is set, never which one.
        let shown = held[0]
            .details
            .iter()
            .map(|detail| format!("{}: {}", detail.label, detail.value))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!shown.contains("s3cret-value"), "{shown}");
        let statements = app.statements();
        assert!(
            !["INSERT", "UPDATE", "DELETE"]
                .iter()
                .any(|write| statements.contains(write)),
            "{action} wrote: {statements}"
        );
    }
}

#[tokio::test]
async fn only_a_request_that_disables_and_changes_nothing_else_is_not_an_update() {
    for (body, action) in [
        (json!({ "enabled": false }), "disable_oidc_provider"),
        (json!({ "enabled": true }), "update_oidc_provider"),
        (json!({}), "update_oidc_provider"),
        (
            json!({ "enabled": false, "default_role": "admin" }),
            "update_oidc_provider",
        ),
        (
            json!({ "enabled": false, "client_secret": "s3cret-value" }),
            "update_oidc_provider",
        ),
        (
            json!({ "enabled": false, "trust_idp_email": true }),
            "update_oidc_provider",
        ),
        (
            json!({ "enabled": false, "jit_provisioning": true }),
            "update_oidc_provider",
        ),
        (
            json!({ "enabled": false, "confirm_privileged_roles": false }),
            "update_oidc_provider",
        ),
        (
            json!({ "enabled": false, "unlink_users": true }),
            "update_oidc_provider",
        ),
    ] {
        let app = gated(mock().append_query_results([vec![provider()]]));

        // The authorizer stops both: what matters is what it was asked.
        app.send(
            "PATCH",
            "/admin/oidc/providers/2",
            administrators_key(),
            None,
            Some(body.clone()),
        )
        .await;

        let asked = app.authorizer.asked();
        assert_eq!(asked.len(), 1, "{body}");
        assert_eq!(asked[0].0, action, "{body}");
    }
}

#[tokio::test]
async fn a_disable_held_as_an_update_still_runs_as_the_approved_update() {
    let app = gated(mock().append_query_results([vec![provider()]]));
    let approved = ApprovedChange::new(41, "update_oidc_provider")
        .with_precondition(Some(super::provider_fingerprint(&provider())));

    app.send(
        "PATCH",
        "/admin/oidc/providers/2",
        session_of(ADMIN, Role::Admin),
        Some(approved.clone()),
        Some(json!({ "enabled": false })),
    )
    .await;

    assert!(approved.was_claimed());
}

/// What the provider is set to counts, not when its row was last touched.
#[test]
fn a_provider_differs_by_its_settings_and_not_by_its_bookkeeping() {
    let held_against = super::provider_fingerprint(&provider());
    let mut now = provider();
    now.cloud_sessions_confirmed_at = Some(chrono::Utc::now());
    now.updated_at = chrono::Utc::now();
    assert_eq!(held_against, super::provider_fingerprint(&now));

    let changes: [fn(&mut oidc_providers::Model); 5] = [
        |changed| changed.issuer_url = "https://somewhere-else.example.net".to_string(),
        |changed| changed.client_secret_encrypted = "another secret".to_string(),
        |changed| changed.enabled = !changed.enabled,
        |changed| changed.trust_idp_email = !changed.trust_idp_email,
        |changed| changed.default_role = "admin".to_string(),
    ];
    for (nth, change) in changes.into_iter().enumerate() {
        let mut changed = now.clone();
        change(&mut changed);
        assert_ne!(
            held_against,
            super::provider_fingerprint(&changed),
            "change {nth}"
        );
    }
}

#[tokio::test]
async fn an_approved_change_to_a_provider_changed_since_is_refused() {
    let mut now = provider();
    now.issuer_url = "https://somewhere-else.example.net".to_string();
    let app = gated(mock().append_query_results([vec![now]]));
    let approved = ApprovedChange::new(41, "create_oidc_role_mapping")
        .with_precondition(Some(super::provider_fingerprint(&provider())));

    let (status, problem) = read_json(
        app.send(
            "POST",
            "/admin/oidc/providers/2/role-mappings",
            session_of(ADMIN, Role::Admin),
            Some(approved.clone()),
            Some(json!({ "idp_group": "admins", "role": "admin", "priority": 1 })),
        )
        .await,
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE");
    assert!(!approved.was_claimed());
    assert!(!app.statements().contains("INSERT"));
}

/// The gate reads the provider without a lock. When it changes between that
/// and the write, the write itself refuses.
#[tokio::test]
async fn an_approved_change_is_refused_when_the_provider_changes_before_it_is_written() {
    for (method, uri, body, action) in [
        (
            "PATCH",
            "/admin/oidc/providers/2",
            Some(json!({ "enabled": true })),
            "update_oidc_provider",
        ),
        (
            "POST",
            "/admin/oidc/providers/2/role-mappings",
            Some(json!({ "idp_group": "admins", "role": "admin", "priority": 1 })),
            "create_oidc_role_mapping",
        ),
        (
            "DELETE",
            "/admin/oidc/role-mappings/5",
            None,
            "delete_oidc_role_mapping",
        ),
    ] {
        let mut db = mock();
        // The gate's read, and for a mapping the service's own, before it
        // locks the row.
        for _ in 0..if method == "PATCH" { 1 } else { 2 } {
            if method == "DELETE" {
                db = db.append_query_results([vec![mapping()]]);
            }
            db = db.append_query_results([vec![provider()]]);
        }
        let mut disabled = provider();
        disabled.enabled = false;
        let app = gated(db.append_query_results([vec![disabled]]));
        let approved = ApprovedChange::new(41, action)
            .with_requested_by(Some(12))
            .with_requester_rights(temps_core::RequesterRights {
                administers: true,
                permissions: vec!["settings:write".to_string(), "users:manage".to_string()],
            })
            .with_precondition(Some(super::provider_fingerprint(&provider())));

        let (status, problem) = read_json(
            app.send(
                method,
                uri,
                session_of(ADMIN, Role::Admin),
                Some(approved.clone()),
                body,
            )
            .await,
        )
        .await;

        assert!(approved.was_claimed(), "{action}: the gate let it through");
        assert_eq!(status, StatusCode::CONFLICT, "{action}: {problem}");
        assert_eq!(problem["error_code"], "APPROVED_CHANGE_STALE", "{action}");
        let statements = app.statements();
        assert!(statements.contains("FOR UPDATE"), "{action}: {statements}");
        assert!(
            ["INSERT", r#"UPDATE "oidc"#, "DELETE", "COMMIT"]
                .iter()
                .all(|write| !statements.contains(write)),
            "{action} wrote: {statements}"
        );
    }
}

fn count(of: i64) -> Vec<std::collections::BTreeMap<&'static str, sea_orm::Value>> {
    vec![std::collections::BTreeMap::from([(
        "num_items",
        sea_orm::Value::BigInt(Some(of)),
    )])]
}

/// Pointing a provider at another directory unlinks its people, which whoever
/// asks has to accept. Held first, they would never be told, and the approved
/// request would fail.
#[tokio::test]
async fn an_edit_that_would_unlink_people_says_so_before_it_waits() {
    for accepted in [false, true] {
        let app = gated(
            mock()
                .append_query_results([vec![provider()]])
                .append_query_results([Vec::<oidc_providers::Model>::new()])
                .append_query_results([count(3)]),
        );
        let (status, problem) = read_json(
            app.send(
                "PATCH",
                "/admin/oidc/providers/2",
                administrators_key(),
                None,
                Some(json!({
                    "issuer_url": "https://somewhere-else.example.net",
                    "unlink_users": accepted,
                })),
            )
            .await,
        )
        .await;

        let held = app.held.recorded();
        if accepted {
            assert_eq!(status, StatusCode::FORBIDDEN, "{problem}");
            assert_eq!(problem["error_code"], "APPROVAL_REQUIRED");
            let shown = format!("{:?}", held.first().expect("one request").details);
            assert!(shown.contains("Unlinked and signed out"), "{shown}");
        } else {
            assert_eq!(status, StatusCode::CONFLICT, "{problem}");
            assert_eq!(problem["linked_users"], 3, "{problem}");
            assert!(held.is_empty());
        }
        assert!(!app.statements().contains(r#"UPDATE ""#));
    }
}

/// An approved edit runs as the approver, who may manage users. What it may
/// change is what the person who asked for it may change.
#[tokio::test]
async fn an_approved_edit_changes_no_more_than_its_requester_may() {
    for (permissions, body, allowed) in [
        (
            vec!["settings:write"],
            json!({ "default_role": "admin" }),
            false,
        ),
        (vec!["settings:write"], json!({ "name": "Renamed" }), true),
        (
            vec!["settings:write", "users:manage"],
            json!({ "default_role": "admin" }),
            true,
        ),
    ] {
        let app = gated(
            mock()
                // The handler's read, the locked row, and the row as written.
                .append_query_results([vec![provider()]])
                .append_query_results([vec![provider()]])
                .append_query_results([vec![provider()]]),
        );
        let approved = ApprovedChange::new(41, "update_oidc_provider")
            .with_requested_by(Some(12))
            .with_requester_rights(temps_core::RequesterRights {
                administers: false,
                permissions: permissions.iter().map(ToString::to_string).collect(),
            })
            .with_precondition(Some(super::provider_fingerprint(&provider())));

        let (status, problem) = read_json(
            app.send(
                "PATCH",
                "/admin/oidc/providers/2",
                session_of(ADMIN, Role::Admin),
                Some(approved),
                Some(body.clone()),
            )
            .await,
        )
        .await;

        let expected = if allowed {
            StatusCode::OK
        } else {
            StatusCode::FORBIDDEN
        };
        assert_eq!(status, expected, "{permissions:?} {body}: {problem}");
        assert_eq!(
            app.statements().contains(r#"UPDATE "oidc_providers""#),
            allowed,
            "{permissions:?} {body}"
        );
    }
}
