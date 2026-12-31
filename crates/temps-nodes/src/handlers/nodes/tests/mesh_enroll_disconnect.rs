// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! `temps join` without an address creates a pairing and then its audit
//! record. A worker that disconnects in between does not leave a pairing
//! without the record, which is also what raises the "Worker node enrolled or
//! paired" notification.

use super::*;

#[tokio::test]
async fn an_outbound_pairing_is_audited_after_the_worker_disconnects() {
    let Some(test_db) = migrated_test_db().await else {
        return;
    };
    let db = test_db.connection_arc();
    temps_network::mesh::enable(db.as_ref(), Some("10.201.0.0/24"), Some(51820), None)
        .await
        .unwrap();
    temps_network::mesh::publish_control_plane(
        db.as_ref(),
        "Y29udHJvbC1wbGFuZS1rZXktMzItYnl0ZXMtbG9uZyE=",
        Some("198.51.100.1:51820".parse().unwrap()),
        &temps_network::mesh::load_settings(db.as_ref())
            .await
            .unwrap()
            .unwrap(),
    )
    .await
    .unwrap();
    let tokens = temps_config::EnrollmentTokenService::new(db.clone());
    let (join_token, _token) = tokens
        .mint(temps_config::MintParams {
            max_uses: 1,
            ttl_secs: 3600,
            bound_node_name: Some("edge-1".to_string()),
            bound_labels: None,
            created_by_user_id: None,
            ca_fingerprint: None,
        })
        .await
        .unwrap();
    let audit = Arc::new(GatedAudit::default());
    let app = make_app_with_audit(
        db.clone(),
        Arc::new(temps_config::ConfigService::new(
            test_server_config(),
            db.clone(),
        )),
        Arc::new(temps_core::EncryptionService::new("01234567890123456789012345678901").unwrap()),
        db.clone(),
        audit.clone(),
    );
    let request = Request::builder()
        .method("POST")
        .uri("/internal/nodes/mesh-enroll")
        .header("content-type", "application/json")
        .body(Body::from(
            mesh_enroll_body("edge-1", &join_token).to_string(),
        ))
        .unwrap();

    let mut response = Box::pin(app.oneshot(request));
    tokio::select! {
        response = &mut response => panic!("answered before its record: {response:?}"),
        _ = audit.reached.notified() => {}
    }
    drop(response);
    audit.release.notify_one();

    tokio::time::timeout(std::time::Duration::from_secs(5), audit.stored.notified())
        .await
        .expect("the record is stored although the worker left");
    let pairings = temps_entities::node_pairings::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(pairings.len(), 1, "the pairing the record is about exists");
}
