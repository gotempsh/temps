// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Tokens and an `encryption_key` file that is not, or not clearly, the one of
//! the installation.

use super::*;
use sea_orm::PaginatorTrait;
use temps_config::data_keys::DataKeys;
use temps_core::saves::Saves;

const OTHER_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn encryption(key: &str) -> Arc<EncryptionService> {
    Arc::new(EncryptionService::new(key).unwrap())
}

/// The token service of a server that starts with `key`.
async fn started(db: &TestDatabase, key: &str) -> DeploymentTokenService {
    let encryption = encryption(key);
    let provider = Arc::new(encryption.local_key_provider());
    DataKeys::new(db.connection_arc(), encryption.clone(), provider)
        .ensure_derivation_key()
        .await
        .expect("the server starts");
    DeploymentTokenService::new(db.connection_arc(), encryption)
}

/// A secret somebody entered, encrypted with `key`.
async fn enter_secret(db: &TestDatabase, name: &str, key: &str) {
    db.execute_sql(&format!(
        "INSERT INTO notification_providers \
         (name, provider_type, config, enabled, created_at, updated_at) \
         VALUES ('{name}', 'email', '{}', true, now(), now())",
        encryption(key).encrypt_string("{}").unwrap()
    ))
    .await
    .unwrap();
}

async fn stored(db: &TestDatabase, token_id: i32) -> DeploymentTokenModel {
    DeploymentTokenEntity::find_by_id(token_id)
        .one(db.db.as_ref())
        .await
        .unwrap()
        .expect("the token is stored")
}

async fn deploy(
    service: &DeploymentTokenService,
    project_id: i32,
) -> Result<DeploymentTokenForDeploy, DeploymentTokenServiceError> {
    service
        .get_or_create_deployment_token(project_id, None, None)
        .await
}

fn request(name: &str) -> CreateDeploymentTokenRequest {
    CreateDeploymentTokenRequest {
        name: name.to_string(),
        environment_id: None,
        deployment_id: None,
        permissions: None,
        expires_at: None,
    }
}

#[tokio::test]
async fn no_token_is_made_that_the_right_key_could_not_read() {
    let Some((db, before, project)) = setup_test_env().await else {
        return;
    };
    let kept = before
        .create_token(project.id, Some(1), request("kept"))
        .await
        .unwrap();
    enter_secret(&db, "mail", TEST_ENCRYPTION_KEY).await;
    let service = started(&db, OTHER_KEY).await;

    let refusals = [
        deploy(&service, project.id).await.unwrap_err(),
        service
            .create_token(project.id, Some(1), request("new"))
            .await
            .unwrap_err(),
        service.rotate_token(project.id, kept.id).await.unwrap_err(),
    ];
    for refusal in refusals {
        assert!(refusal.is_refused_by_key(), "{refusal}");
        assert_eq!(refusal.to_problem().status_code, StatusCode::CONFLICT);
        assert!(
            refusal
                .to_string()
                .contains(&format!("project {}", project.id)),
            "{refusal}"
        );
    }
    let count = DeploymentTokenEntity::find()
        .count(db.db.as_ref())
        .await
        .unwrap();
    assert_eq!(count, 1);
    service.validate_token(&kept.token).await.expect("it works");

    // The token of a run is used right away and never read again.
    service
        .create_token(project.id, None, request("workflow-run-1"))
        .await
        .expect("a run gets its token");
}

/// What an earlier version left behind: it made tokens with the wrong key.
#[tokio::test]
async fn a_deploy_replaces_a_token_that_nothing_reads_any_more() {
    let Some((db, wrong, project)) = setup_test_env().await else {
        return;
    };
    let lost = issued(deploy(&wrong, project.id).await.unwrap());
    let narrowed = DeploymentTokenActiveModel {
        id: Set(lost.token_id),
        permissions: Set(Some(serde_json::json!(["events:write"]))),
        ..Default::default()
    };
    let old = narrowed.update(db.db.as_ref()).await.unwrap();
    // Somebody's token of the same time is not one Temps reads.
    let own = wrong
        .create_token(project.id, Some(1), request("own"))
        .await
        .unwrap();
    enter_secret(&db, "mail", OTHER_KEY).await;
    let service = started(&db, OTHER_KEY).await;
    let unreadable = || async {
        let listed = service.list_tokens(project.id, 1, 20).await.unwrap().tokens;
        let unreadable = listed.into_iter().filter(|token| token.unreadable);
        unreadable.map(|token| token.id).collect::<Vec<_>>()
    };
    assert_eq!(unreadable().await, [lost.token_id]);

    // Two deployments at once get one token.
    let (one, other) = tokio::join!(deploy(&service, project.id), deploy(&service, project.id));
    let (new, same) = (issued(one.unwrap()), issued(other.unwrap()));
    assert_eq!((new.token_id, &new.token), (same.token_id, &same.token));
    assert_ne!(new.token_id, lost.token_id);
    assert!(new.can_write_telemetry && !new.can_upload_source_maps);

    let replacement = stored(&db, new.token_id).await;
    assert!(replacement.auto_injected);
    assert_eq!(replacement.name, old.name);
    assert_eq!(replacement.permissions, old.permissions);
    assert_eq!(replacement.expires_at, old.expires_at);
    // Running deployments still have the old one.
    let earlier = stored(&db, lost.token_id).await;
    assert!(earlier.is_active && !earlier.auto_injected);
    assert_eq!(earlier.name, format!("{} (replaced, {})", old.name, old.id));
    for token in [&lost.token, &new.token, &own.token] {
        service.validate_token(token).await.expect("it works");
    }
    assert_eq!(stored(&db, own.id).await.name, "own");
    assert!(unreadable().await.is_empty());

    let again = issued(deploy(&service, project.id).await.unwrap());
    assert_eq!(again.token_id, new.token_id);

    // What the project allows its apps holds for both, and for no other.
    let given = |id| {
        let db = &db;
        async move { stored(db, id).await.permissions.unwrap() }
    };
    let own_before = given(own.id).await;
    for (mode, expected) in [
        (DeploymentApiAccess::Full, serde_json::json!(["*"])),
        (
            DeploymentApiAccess::NoToken,
            serde_json::json!(["events:write"]),
        ),
    ] {
        let change = service
            .set_deployment_api_access(
                project.id,
                temps_entities::project_deployment_api_access::SetDeploymentApiAccessRequest {
                    mode,
                    features: Vec::new(),
                },
            )
            .await
            .unwrap();
        assert_eq!(change.updated_tokens, 2);
        assert_eq!(given(lost.token_id).await, expected);
        assert_eq!(given(new.token_id).await, expected);
        assert_eq!(given(own.id).await, own_before);
    }
}

/// Another key may open the token, so it stays as it is for that one.
#[tokio::test]
async fn a_token_another_key_may_read_is_kept_and_said_to_be_unreadable() {
    let Some((db, right, project)) = setup_test_env().await else {
        return;
    };
    let token = issued(deploy(&right, project.id).await.unwrap());
    let before = stored(&db, token.token_id).await;
    enter_secret(&db, "mail", TEST_ENCRYPTION_KEY).await;
    enter_secret(&db, "chat", OTHER_KEY).await;

    // It opens one of two secrets, so new values are not refused.
    let service = started(&db, OTHER_KEY).await;
    assert_eq!(service.encryption_service.saves(), Saves::Open);
    let outcomes = [
        deploy(&service, project.id).await.unwrap(),
        service
            .find_deployment_token(project.id, None)
            .await
            .unwrap()
            .expect("there is one"),
    ];
    for outcome in outcomes {
        assert!(
            matches!(
                outcome,
                DeploymentTokenForDeploy::Withheld { token_id, reason: WithheldDeploymentTokenReason::Unreadable }
                    if token_id == token.token_id
            ),
            "{outcome:?}"
        );
    }
    assert_eq!(stored(&db, token.token_id).await, before);
    let listed = service.list_tokens(project.id, 1, 20).await.unwrap().tokens;
    assert!(listed.iter().all(|token| token.unreadable));

    // With the original file it is read as before.
    let back = issued(deploy(&right, project.id).await.unwrap());
    assert_eq!(back.token, token.token);
}

/// The token that is replaced takes a free name, not one of somebody's own token.
#[tokio::test]
async fn a_token_is_replaced_although_its_later_name_is_taken() {
    let Some((db, wrong, project)) = setup_test_env().await else {
        return;
    };
    let lost = issued(deploy(&wrong, project.id).await.unwrap());
    let old = stored(&db, lost.token_id).await;
    let taken = format!("{} (replaced, {})", old.name, old.id);
    let own = wrong
        .create_token(project.id, Some(1), request(&taken))
        .await
        .unwrap();
    enter_secret(&db, "mail", OTHER_KEY).await;
    let service = started(&db, OTHER_KEY).await;

    let new = issued(deploy(&service, project.id).await.unwrap());
    assert_ne!(new.token_id, lost.token_id);
    assert_eq!(stored(&db, new.token_id).await.name, old.name);
    assert_eq!(
        stored(&db, lost.token_id).await.name,
        format!("{} (replaced, {}, 2)", old.name, old.id)
    );
    assert_eq!(stored(&db, own.id).await.name, taken);
    for token in [&lost.token, &new.token, &own.token] {
        service.validate_token(token).await.expect("it works");
    }
}

/// No deploy injects or replaces one that was stopped or has expired, so nothing
/// is said about its stored value.
#[tokio::test]
async fn only_a_token_that_works_is_said_to_be_unreadable() {
    let Some((db, wrong, project)) = setup_test_env().await else {
        return;
    };
    let lost = issued(deploy(&wrong, project.id).await.unwrap());
    enter_secret(&db, "mail", OTHER_KEY).await;
    let service = started(&db, OTHER_KEY).await;
    let past = Utc::now() - chrono::Duration::days(1);
    for (is_active, expires_at, unreadable) in [
        (true, None, true),
        (false, None, false),
        (true, Some(past), false),
    ] {
        let state = DeploymentTokenActiveModel {
            id: Set(lost.token_id),
            is_active: Set(is_active),
            expires_at: Set(expires_at),
            ..Default::default()
        };
        state.update(db.db.as_ref()).await.unwrap();
        let listed = service.list_tokens(project.id, 1, 20).await.unwrap().tokens;
        assert_eq!(
            listed
                .iter()
                .map(|token| token.unreadable)
                .collect::<Vec<_>>(),
            [unreadable],
            "active: {is_active}, expires: {expires_at:?}"
        );
        if !unreadable {
            assert!(matches!(
                deploy(&service, project.id).await.unwrap(),
                DeploymentTokenForDeploy::Withheld { token_id, .. } if token_id == lost.token_id
            ));
        }
    }
}

/// A name of the longest length still gets its suffix, also when it is taken.
#[test]
fn the_name_of_a_replaced_token_keeps_to_the_longest_length() {
    let long = "é".repeat(TOKEN_NAME_MAX_CHARS);
    let mut taken = std::collections::HashSet::new();
    for suffix in [
        " (replaced, 2147483647)",
        " (replaced, 2147483647, 2)",
        " (replaced, 2147483647, 3)",
    ] {
        let name = replaced_token_name(&long, i32::MAX, &taken);
        assert_eq!(name.chars().count(), TOKEN_NAME_MAX_CHARS);
        assert!(name.ends_with(suffix), "{name}");
        taken.insert(name);
    }
}
