// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Deleting the sign-in provider Temps Cloud manages is a change to single
//! sign-on: one "Single sign-on changed" notification for each deletion,
//! whether console access was switched off, the instance disconnected or
//! Temps Cloud asked for it, and none when there was no provider to delete.

use super::*;
use temps_core::security_events::classify_security_event;

fn managed_provider() -> temps_entities::oidc_providers::Model {
    let now = chrono::Utc::now();
    temps_entities::oidc_providers::Model {
        id: 1,
        name: "Temps Cloud".into(),
        issuer_url: "https://cloud.example.test".into(),
        client_id: "console-client".into(),
        client_secret_encrypted: "encrypted".into(),
        scopes: "openid email profile".into(),
        jit_provisioning: true,
        enabled: true,
        template: "temps_cloud".into(),
        group_claim: "groups".into(),
        role_claim: "role".into(),
        default_role: "user".into(),
        trust_idp_email: false,
        managed_by_cloud: true,
        admin_only_role_required: true,
        confirm_privileged_roles: false,
        cloud_sessions_confirmed_at: None,
        created_at: now,
        updated_at: now,
    }
}

/// Single sign-on settings that hold the managed provider, or none.
fn oidc_holding(provider: bool) -> Arc<temps_auth::oidc_service::OidcService> {
    let mut db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres);
    if provider {
        let ended: std::collections::BTreeMap<String, sea_orm::Value> = ["sessions", "grants"]
            .map(|column| (column.to_string(), sea_orm::Value::BigInt(Some(1))))
            .into();
        db = db
            .append_query_results([vec![managed_provider()]])
            // Nobody signs in through it.
            .append_query_results([Vec::<temps_entities::users::Model>::new()])
            .append_query_results([vec![ended]])
            // Login states, session lock, late ingress grants, role requests,
            // mappings and the provider itself.
            .append_exec_results(vec![
                sea_orm::MockExecResult {
                    last_insert_id: 0,
                    rows_affected: 1,
                };
                6
            ]);
    } else {
        db = db.append_query_results([Vec::<temps_entities::oidc_providers::Model>::new()]);
    }
    let db = Arc::new(db.into_connection());
    let encryption = || {
        Arc::new(temps_core::EncryptionService::new_from_password(
            "managed-provider-test",
        ))
    };
    Arc::new(temps_auth::oidc_service::OidcService::new(
        db.clone(),
        encryption(),
        Arc::new(temps_auth::UserService::new(db, encryption())),
    ))
}

/// The audited operations, and how many of them raise "Single sign-on
/// changed".
fn sign_on_alerts(audit: &PayloadAudit) -> (Vec<String>, usize) {
    let recorded = audit.0.lock().expect("not poisoned").clone();
    let alerts = recorded
        .iter()
        .filter(|(operation, payload)| {
            classify_security_event(operation, Some(42), &payload.to_string())
                .expect("an audit payload is classified")
                .is_some_and(|matched| matched.rule.key == "single_sign_on_changed")
        })
        .count();
    let operations = recorded
        .into_iter()
        .map(|(operation, _)| operation)
        .collect();
    (operations, alerts)
}

/// Switch console access off on an instance that holds the managed provider,
/// or holds none.
async fn console_access_switched_off(provider: bool) -> (Vec<String>, usize) {
    let (_temp, service) = cloud_service_on(
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([vec![settings_row()], vec![settings_row()]])
            .append_query_results(vec![Vec::<temps_entities::settings::Model>::new(); 6]),
    );
    service.set_oidc_service(oidc_holding(provider));
    let audit = Arc::new(PayloadAudit::default());
    let destination = SecurityDestination::new(&service, false);
    let (status, _, answer) = call(
        cloud_routes(service, audit.clone(), destination, None),
        Method::PATCH,
        "/cloud/features",
        Some(serde_json::json!({ "console_access_enabled": false })),
        Some(principal(Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    sign_on_alerts(&audit)
}

#[tokio::test]
async fn switching_console_access_off_reports_the_deleted_provider_once() {
    let (operations, alerts) = console_access_switched_off(true).await;

    assert_eq!(
        operations,
        [
            "CLOUD_FEATURES_UPDATED",
            "cloud.console_oidc_provider.revoked"
        ]
    );
    assert_eq!(alerts, 1, "one notification for the one deletion");
}

/// Console access was never used, or its provider is already gone: nothing
/// was deleted, so single sign-on did not change.
#[tokio::test]
async fn switching_console_access_off_without_a_provider_reports_nothing() {
    let (operations, alerts) = console_access_switched_off(false).await;

    assert_eq!(operations, ["CLOUD_FEATURES_UPDATED"]);
    assert_eq!(alerts, 0);
}

/// Disconnect an instance that holds the managed provider, or holds none.
/// The managed backup source cannot be read afterwards, which fails the
/// request and leaves what was done before it to be audited.
async fn disconnected(provider: bool) -> (Vec<String>, usize) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let backend = format!("http://{}/", listener.local_addr().expect("its address"));
    let cloud = Router::new().route("/v1/revoke", post(|| async { StatusCode::OK }));
    tokio::spawn(async move { axum::serve(listener, cloud).await });
    let (_temp, service) = cloud_service_linked_to(
        Some(&backend),
        sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<temps_entities::s3_sources::Model>::new()])
            .append_query_errors([sea_orm::DbErr::Custom("connection reset".to_string())]),
    );
    service.set_oidc_service(oidc_holding(provider));
    let audit = Arc::new(PayloadAudit::default());
    let destination = SecurityDestination::new(&service, false);
    let (status, _, answer) = call(
        cloud_routes(service, audit.clone(), destination, None),
        Method::DELETE,
        "/cloud",
        None,
        Some(principal(Role::Admin)),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answer}");
    sign_on_alerts(&audit)
}

#[tokio::test]
async fn disconnecting_reports_the_deleted_provider_once() {
    let (operations, alerts) = disconnected(true).await;

    assert_eq!(
        operations,
        [
            "CLOUD_LINK_DISCONNECTED",
            "cloud.console_oidc_provider.revoked"
        ]
    );
    assert_eq!(alerts, 1, "one notification for the one deletion");
}

#[tokio::test]
async fn disconnecting_without_a_provider_reports_nothing_about_sign_on() {
    let (operations, alerts) = disconnected(false).await;

    assert_eq!(operations, ["CLOUD_LINK_DISCONNECTED"]);
    assert_eq!(alerts, 0);
}

/// Temps Cloud asks over the link to delete the provider it manages. No
/// request of an operator records that deletion, so the link's own handler
/// does: one audit record naming no user and saying who asked, which is one
/// notification, and nothing when there was no provider to delete.
#[tokio::test]
async fn a_deletion_temps_cloud_asks_for_is_recorded_and_reported_once() {
    for provider in [true, false] {
        let (_temp, service) = cloud_service_on(sea_orm::MockDatabase::new(
            sea_orm::DatabaseBackend::Postgres,
        ));
        service.set_oidc_service(oidc_holding(provider));
        let audit = Arc::new(PayloadAudit::default());
        let from_cloud = crate::ConsoleOidcAdapter::new(service, audit.clone());

        temps_cloud_client::ConsoleOidcSink::on_revoke(&from_cloud).await;

        let recorded = audit.0.lock().expect("not poisoned").clone();
        if !provider {
            assert!(recorded.is_empty(), "{recorded:?}");
            continue;
        }
        let [(operation, payload)] = recorded.as_slice() else {
            panic!("one audit record for the one deletion: {recorded:?}");
        };
        assert_eq!(operation, "cloud.console_oidc_provider.revoked");
        assert!(payload["context"]["user_id"].is_null(), "{payload}");
        let matched = classify_security_event(operation, None, &payload.to_string())
            .expect("an audit payload is classified")
            .expect("the deletion is a security event");
        assert_eq!(matched.rule.key, "single_sign_on_changed");
        assert!(
            matched
                .details
                .contains(&("Requested by", "Temps Cloud".to_string())),
            "{:?}",
            matched.details
        );
    }
}
