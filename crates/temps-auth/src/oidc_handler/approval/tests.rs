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
            mock(),
        ),
        (
            "PATCH",
            "/admin/oidc/providers/2",
            Some(json!({ "default_role": "admin", "client_secret": "s3cret-value" })),
            "update_oidc_provider",
            mock().append_query_results([vec![provider()]]),
        ),
        (
            "POST",
            "/admin/oidc/providers/2/role-mappings",
            Some(json!({ "idp_group": "everyone", "role": "admin", "priority": 1 })),
            "create_oidc_role_mapping",
            mock().append_query_results([vec![provider()]]),
        ),
        (
            "DELETE",
            "/admin/oidc/role-mappings/5",
            None,
            "delete_oidc_role_mapping",
            mock()
                .append_query_results([vec![mapping()]])
                .append_query_results([vec![provider()]]),
        ),
    ];
    for (method, uri, body, action, db) in cases {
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
        assert_eq!(held[0].required_permission, "settings:write");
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
        // The gate's read and the service's own, before it locks the row.
        for _ in 0..2 {
            if method == "DELETE" {
                db = db.append_query_results([vec![mapping()]]);
            }
            db = db.append_query_results([vec![provider()]]);
        }
        let mut disabled = provider();
        disabled.enabled = false;
        let app = gated(db.append_query_results([vec![disabled]]));
        let approved = ApprovedChange::new(41, action)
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
