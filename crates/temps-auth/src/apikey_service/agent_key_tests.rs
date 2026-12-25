// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Agent keys (`tkv_`, ADR-132): scoped to one vault bundle, issued only
//! through `insert_agent_key`, and confined to the agent session routes.

use super::*;
use chrono::Duration;
use sea_orm::ConnectionTrait;
use temps_entities::users;
use temps_test_utils::TestDatabase;

/// An admin issuer and a vault bundle the key can be scoped to.
pub(super) async fn setup() -> (TestDatabase, ApiKeyService, users::Model, String) {
    let db = TestDatabase::with_migrations().await.unwrap();
    let issuer = users::ActiveModel {
        email: Set(format!("agent_{}@example.com", uuid::Uuid::new_v4())),
        name: Set("Issuer".into()),
        email_verified: Set(true),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
        mfa_enabled: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    let users = crate::user_service::UserService::new(
        db.db.clone(),
        crate::mfa_guard::test_support::encryption(),
    );
    users.initialize_roles().await.unwrap();
    users
        .assign_role_by_type(issuer.id, temps_entities::types::RoleType::Admin)
        .await
        .unwrap();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let bundle_id = format!("bundle_{suffix}");
    db.db
        .execute_unprepared(&format!(
            "INSERT INTO access_services(id,name,policy,max_ttl_seconds,enabled,version)
              VALUES('svc_{suffix}','Agents','{{}}',3600,true,1);
             INSERT INTO access_vaults(id,name,service_ids) VALUES('vault_{suffix}','Agents',ARRAY['svc_{suffix}']);
             INSERT INTO access_bundles(id,vault_id,name,service_ids,ttl_seconds,version)
              VALUES('{bundle_id}','vault_{suffix}','Agents',ARRAY['svc_{suffix}'],3600,1);"
        ))
        .await
        .unwrap();
    let service = ApiKeyService::new(db.db.clone());
    (db, service, issuer, bundle_id)
}

#[tokio::test]
async fn an_agent_key_authenticates_only_as_its_bundle_launcher() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "laptop agent",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    assert!(secret.expose().starts_with(AGENT_KEY_PREFIX));
    assert_eq!(row.key_prefix, &secret.expose()[..8]);
    assert_eq!(row.role_type, "vault_launcher");

    let validated = service
        .validate_api_key_with_scope(secret.expose(), None)
        .await
        .unwrap();
    assert_eq!(validated.bundle_id.as_deref(), Some(bundle_id.as_str()));
    assert_eq!(validated.role, Some(Role::VaultLauncher));
    let auth = validated.into_auth_context();
    assert_eq!(auth.api_key_bundle(), Some(bundle_id.as_str()));
    // It holds the session permission and nothing else.
    assert!(auth.has_permission(&Permission::VaultAgentSessionsWrite));
    for permission in Permission::all() {
        if permission != Permission::VaultAgentSessionsWrite {
            assert!(!auth.has_permission(&permission), "{permission}");
        }
    }
    // Only its three session requests are allowed; routes any
    // authenticated caller reaches are refused.
    assert!(temps_authz::enforce_api_key_request(
        &auth,
        &axum::http::Method::POST,
        "/api/vault-agent/sessions"
    )
    .is_ok());
    for (method, path) in [
        (axum::http::Method::GET, "/api/user/me"),
        (axum::http::Method::GET, "/api/platform/version"),
        (axum::http::Method::GET, "/api/api-keys"),
        (axum::http::Method::GET, "/api/vaults"),
        (axum::http::Method::GET, "/api/projects/1"),
        (axum::http::Method::GET, "/api/vault-agent/sessions"),
        (axum::http::Method::DELETE, "/api/vault-agent/sessions"),
    ] {
        assert!(
            temps_authz::enforce_api_key_request(&auth, &method, path).is_err(),
            "{method} {path}"
        );
    }
    // The unscoped validator, used by adapters that cannot confine a key,
    // refuses it.
    assert!(service.validate_api_key(secret.expose()).await.is_err());

    // A secret whose prefix disagrees with the row is refused.
    let as_plain = secret.expose().replacen(AGENT_KEY_PREFIX, "tk_", 1);
    assert!(service
        .validate_api_key_with_scope(&as_plain, None)
        .await
        .is_err());
}

#[tokio::test]
async fn agent_keys_are_issued_only_from_a_vault_with_a_bounded_expiry() {
    let (db, service, issuer, bundle_id) = setup().await;
    let error = service
        .create_api_key(
            issuer.id,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                name: "sneaky launcher".into(),
                role_type: "vault_launcher".into(),
                permissions: None,
                expires_at: Some(Utc::now() + Duration::days(1)),
                project_id: None,
                environment_id: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::AgentKeyIssuedFromVault { .. }),
        "{error}"
    );

    let error = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "too long",
        &bundle_id,
        Utc::now() + Duration::days(AGENT_KEY_MAX_DAYS + 1),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::AgentKeyLifetimeTooLong { .. }),
        "{error}"
    );
    let error = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "already expired",
        &bundle_id,
        Utc::now() - Duration::minutes(1),
        None,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryInPast { .. }),
        "{error}"
    );

    // Neither can the generic update stretch it past 90 days from creation.
    let (row, _) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "bounded",
        &bundle_id,
        Utc::now() + Duration::days(10),
        None,
    )
    .await
    .unwrap();
    let error = service
        .update_api_key(
            issuer.id,
            row.id,
            UpdateApiKeyRequest {
                allowed_cidrs: None,
                name: None,
                is_active: None,
                permissions: None,
                expires_at: Some(Some(
                    row.created_at + Duration::days(AGENT_KEY_MAX_DAYS + 1),
                )),
            },
            crate::KeyCaller::confirmed_session(true),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::AgentKeyExpiryTooLate { .. }),
        "{error}"
    );
    // Nor clear it.
    let error = service
        .update_api_key(
            issuer.id,
            row.id,
            UpdateApiKeyRequest {
                allowed_cidrs: None,
                name: None,
                is_active: None,
                permissions: None,
                expires_at: Some(None),
            },
            crate::KeyCaller::confirmed_session(true),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryRequired { api_key_id } if api_key_id == row.id),
        "{error}"
    );
}

/// Whether an agent key's expiry changes is decided against the row the
/// update writes. A non-administrator who read day 30 and sends it back
/// after an administrator shortened it to day 1 is changing it, and is
/// refused; sending the current value back with a rename is not.
#[tokio::test]
async fn a_stale_expiry_from_a_non_administrator_cannot_undo_a_shortening() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, _) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "stale expiry",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    let read_before = row.expires_at;
    let shortened = Utc::now() + Duration::days(1);
    let expiry = |at| UpdateApiKeyRequest {
        allowed_cidrs: None,
        name: None,
        is_active: None,
        permissions: None,
        expires_at: Some(at),
    };

    service
        .update_api_key(
            issuer.id,
            row.id,
            expiry(Some(shortened)),
            crate::KeyCaller::confirmed_session(true),
        )
        .await
        .unwrap();
    let error = service
        .update_api_key(
            issuer.id,
            row.id,
            expiry(read_before),
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ApiKeyServiceError::AgentKeyAdminOnly { api_key_id, .. } if api_key_id == row.id
        ),
        "{error}"
    );
    let stored = service.get_api_key(issuer.id, row.id).await.unwrap();
    assert_eq!(
        stored.expires_at.map(|at| at.timestamp()),
        Some(shortened.timestamp())
    );

    // The current value with a rename needs no administrator.
    let renamed = service
        .update_api_key(
            issuer.id,
            row.id,
            UpdateApiKeyRequest {
                name: Some("renamed".into()),
                ..expiry(stored.expires_at)
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "renamed");
    assert_eq!(renamed.expires_at, stored.expires_at);
}

#[tokio::test]
async fn rotating_an_agent_key_keeps_its_bundle_and_retires_the_old_secret() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, old_secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "rotating",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();

    let rotated = service.rotate_api_key(issuer.id, row.id).await.unwrap();
    assert!(
        rotated.api_key.starts_with(AGENT_KEY_PREFIX),
        "{}",
        rotated.key_prefix
    );
    assert_eq!(rotated.role_type, "vault_launcher");
    assert_eq!(rotated.expires_at, row.expires_at);
    let validated = service
        .validate_api_key_with_scope(&rotated.api_key, None)
        .await
        .unwrap();
    assert_eq!(validated.id, row.id);
    assert_eq!(validated.bundle_id.as_deref(), Some(bundle_id.as_str()));
    assert!(service
        .validate_api_key_with_scope(old_secret.expose(), None)
        .await
        .is_err());
}

#[tokio::test]
async fn a_revoked_agent_key_stays_revoked() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, _) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "revoked",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();

    service.deactivate_api_key(issuer.id, row.id).await.unwrap();
    let error = service
        .activate_api_key(issuer.id, row.id)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::AgentKeyRevoked { .. }),
        "{error}"
    );
}

#[tokio::test]
async fn an_agent_key_stops_working_when_its_issuer_is_no_longer_an_admin() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (_, secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "demoted",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    assert!(service
        .validate_api_key_with_scope(secret.expose(), None)
        .await
        .is_ok());
    db.db
        .execute_unprepared(&format!(
            "DELETE FROM user_roles WHERE user_id = {}",
            issuer.id
        ))
        .await
        .unwrap();
    let Err(error) = service
        .validate_api_key_with_scope(secret.expose(), None)
        .await
    else {
        panic!("a demoted issuer's agent key must be refused");
    };
    assert!(error.to_string().contains("no longer an admin"), "{error}");
}

/// The allowlist runs in the authentication middleware, before any handler:
/// routes that accept any authenticated caller refuse an agent key, while
/// an ordinary key of the same issuer still reaches them.
#[tokio::test]
async fn an_agent_key_is_refused_before_the_handler_on_routes_any_caller_reaches() {
    use crate::http_test_support::{auth_state, router, send_with_headers};
    let (db, service, issuer, bundle_id) = setup().await;
    let (_, secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &CredentialLimits::default(),
        issuer.id,
        "laptop agent",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    let ordinary = service
        .create_api_key(
            issuer.id,
            CreateApiKeyRequest {
                allowed_cidrs: None,
                project_id: None,
                environment_id: None,
                name: "cli".to_string(),
                role_type: "admin".to_string(),
                permissions: None,
                expires_at: Some(Utc::now() + Duration::days(30)),
            },
        )
        .await
        .unwrap();
    let router = router(auth_state(db.db.clone()), db.db.clone());
    let agent = format!("Bearer {}", secret.expose());
    for (method, path) in [("GET", "/user/me"), ("POST", "/logout")] {
        let (status, body) =
            send_with_headers(&router, method, path, &[("authorization", &agent)], None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {body}");
        assert_eq!(
            body["type"], "https://temps.sh/probs/api-key-scope-denied",
            "{method} {path}: {body}"
        );
    }
    let (status, body) = send_with_headers(
        &router,
        "GET",
        "/user/me",
        &[("authorization", &format!("Bearer {}", ordinary.api_key))],
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn a_lower_server_limit_also_holds_for_agent_keys() {
    let (db, _service, issuer, bundle_id) = setup().await;
    let limits = CredentialLimits {
        max_lifetime_days: Some(7),
        ..CredentialLimits::default()
    };
    let issue = |name: &'static str, days: i64| {
        ApiKeyService::insert_agent_key(
            db.db.as_ref(),
            &limits,
            issuer.id,
            name,
            &bundle_id,
            Utc::now() + Duration::days(days),
            None,
        )
    };
    let error = issue("too long", 8).await.unwrap_err();
    assert!(
        matches!(
            error,
            ApiKeyServiceError::LifetimeTooLong { max_days: 7, .. }
        ),
        "{error}"
    );
    issue("allowed", 7).await.unwrap();
}

/// An agent key is held to its allowed networks like any other key, and
/// rotating it keeps them.
#[tokio::test]
async fn an_agent_key_is_refused_from_outside_its_allowed_networks() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &temps_core::CredentialLimits::default(),
        issuer.id,
        "restricted",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    let networks = |list: &[&str]| UpdateApiKeyRequest {
        name: None,
        is_active: None,
        permissions: None,
        expires_at: None,
        allowed_cidrs: Some(list.iter().map(|cidr| cidr.to_string()).collect()),
    };
    service
        .update_api_key(
            issuer.id,
            row.id,
            networks(&["203.0.113.0/24"]),
            crate::KeyCaller::confirmed_session(true),
        )
        .await
        .unwrap();

    let inside = Some("203.0.113.9".parse().unwrap());
    let outside = Some("198.51.100.7".parse().unwrap());
    let rotated = {
        assert!(service
            .validate_api_key_with_scope(secret.expose(), inside)
            .await
            .is_ok());
        for source in [outside, None] {
            assert!(
                service
                    .validate_api_key_with_scope(secret.expose(), source)
                    .await
                    .is_err(),
                "{source:?}"
            );
        }
        service.rotate_api_key(issuer.id, row.id).await.unwrap()
    };
    assert!(service
        .validate_api_key_with_scope(&rotated.api_key, inside)
        .await
        .is_ok());
    assert!(service
        .validate_api_key_with_scope(&rotated.api_key, outside)
        .await
        .is_err());
}

/// Where an agent key may be used from is an administrator's decision, like
/// its expiry: its owner can neither widen nor clear the list once demoted.
#[tokio::test]
async fn only_an_administrator_changes_an_agent_key_s_allowed_networks() {
    let (db, service, issuer, bundle_id) = setup().await;
    let (row, _) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &temps_core::CredentialLimits::default(),
        issuer.id,
        "restricted",
        &bundle_id,
        Utc::now() + Duration::days(30),
        None,
    )
    .await
    .unwrap();
    let networks = |list: &[&str]| UpdateApiKeyRequest {
        name: None,
        is_active: None,
        permissions: None,
        expires_at: None,
        allowed_cidrs: Some(list.iter().map(|cidr| cidr.to_string()).collect()),
    };
    service
        .update_api_key(
            issuer.id,
            row.id,
            networks(&["203.0.113.0/24"]),
            crate::KeyCaller::confirmed_session(true),
        )
        .await
        .unwrap();

    for list in [&["0.0.0.0/0"][..], &[]] {
        let error = service
            .update_api_key(
                issuer.id,
                row.id,
                networks(list),
                crate::KeyCaller::confirmed_session(false),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ApiKeyServiceError::AgentKeyAdminOnly { api_key_id, .. } if api_key_id == row.id
            ),
            "{list:?}: {error}"
        );
    }
    // Sending the stored list back with a rename changes nothing about it.
    let renamed = service
        .update_api_key(
            issuer.id,
            row.id,
            UpdateApiKeyRequest {
                name: Some("renamed".into()),
                ..networks(&["203.0.113.0/24"])
            },
            crate::KeyCaller::confirmed_session(false),
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "renamed");
    assert_eq!(
        renamed.allowed_cidrs,
        Some(vec!["203.0.113.0/24".to_string()])
    );
}

/// An agent key an API key issues is held to that key's networks, and does
/// not outlive it.
#[tokio::test]
async fn an_agent_key_issued_by_a_restricted_key_is_held_to_its_limits() {
    let (db, service, issuer, bundle_id) = setup().await;
    let caller = service
        .create_api_key(
            issuer.id,
            CreateApiKeyRequest {
                allowed_cidrs: Some(vec!["203.0.113.0/24".into()]),
                name: "automation".into(),
                role_type: "admin".into(),
                permissions: None,
                expires_at: Some(Utc::now() + Duration::days(10)),
                project_id: None,
                environment_id: None,
            },
        )
        .await
        .unwrap();
    let (row, secret) = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &temps_core::CredentialLimits::default(),
        issuer.id,
        "issued by a key",
        &bundle_id,
        Utc::now() + Duration::days(5),
        Some(caller.id),
    )
    .await
    .unwrap();
    assert_eq!(row.allowed_cidrs, caller.allowed_cidrs);
    assert!(service
        .validate_api_key_with_scope(secret.expose(), Some("198.51.100.7".parse().unwrap()))
        .await
        .is_err());

    let error = ApiKeyService::insert_agent_key(
        db.db.as_ref(),
        &temps_core::CredentialLimits::default(),
        issuer.id,
        "outlives it",
        &bundle_id,
        Utc::now() + Duration::days(20),
        Some(caller.id),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, ApiKeyServiceError::ExpiryExceedsCaller { caller_key_id, .. } if caller_key_id == caller.id),
        "{error}"
    );
}
