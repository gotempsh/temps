// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::tests::{environment_with_deployment, setup_test_env};
use super::*;
use sea_orm::sea_query::OnConflict;
use temps_entities::deployment_tokens::{MANAGED_TELEMETRY, MANAGED_TELEMETRY_REPLACED};
use temps_entities::project_deployment_api_access::{
    permissions_for, DeploymentApiFeature, SetDeploymentApiAccessRequest,
};

fn choose(
    mode: DeploymentApiAccess,
    features: &[DeploymentApiFeature],
) -> SetDeploymentApiAccessRequest {
    SetDeploymentApiAccessRequest {
        mode,
        features: features.to_vec(),
    }
}

fn issued(outcome: DeploymentTokenForDeploy) -> IssuedDeploymentToken {
    match outcome {
        DeploymentTokenForDeploy::Issued(issued) => issued,
        other => panic!("a token is issued: {other:?}"),
    }
}

async fn permissions(service: &DeploymentTokenService, project_id: i32, id: i32) -> Vec<String> {
    service
        .get_token(project_id, id)
        .await
        .unwrap()
        .permissions
        .unwrap()
}

#[test]
fn every_mode_keeps_telemetry_and_a_feature_adds_only_its_own() {
    assert_eq!(permissions_for(DeploymentApiAccess::Full, &[]), ["*"]);
    assert_eq!(
        permissions_for(DeploymentApiAccess::NoToken, &[]),
        ["events:write"]
    );
    assert_eq!(
        permissions_for(
            DeploymentApiAccess::Features,
            &[DeploymentApiFeature::Kv, DeploymentApiFeature::Flags]
        ),
        [
            "flags:read",
            "kv:read",
            "kv:write",
            "kv:delete",
            "events:write"
        ]
    );
    // Together the features cover every permission but the full one and one
    // that opens no endpoint, so none can be needed and impossible to choose.
    let all = permissions_for(DeploymentApiAccess::Features, &DeploymentApiFeature::ALL);
    for permission in DeploymentTokenPermission::all() {
        assert_eq!(
            all.contains(&permission.as_str().to_string()),
            !matches!(
                permission,
                DeploymentTokenPermission::FullAccess | DeploymentTokenPermission::ErrorsRead
            ),
            "{permission:?}"
        );
    }
}

#[test]
fn a_feature_is_stored_under_the_name_it_is_sent_with() {
    for feature in DeploymentApiFeature::ALL {
        assert_eq!(serde_json::to_value(feature).unwrap(), feature.as_str());
    }
}

/// A new project has full access unless the instance's default says otherwise.
/// With none, its deployments get no token until somebody chooses, and can still
/// send telemetry.
#[tokio::test]
async fn a_new_project_follows_the_instances_default() {
    use temps_entities::{projects, settings};
    let Some((db, service, before)) = setup_test_env().await else {
        return;
    };
    let new_project = |slug: &'static str| {
        let mut project: projects::ActiveModel = before.clone().into();
        project.id = sea_orm::ActiveValue::NotSet;
        project.slug = Set(slug.to_string());
        project.insert(db.db.as_ref())
    };
    let opened = new_project("open-by-default").await.unwrap();
    let access = service.deployment_api_access(opened.id).await.unwrap();
    assert_eq!(access.mode, DeploymentApiAccess::Full);

    settings::Entity::insert(settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::json!({ "default_deployment_api_access": "none" })),
        created_at: Set(Utc::now()),
        updated_at: Set(Utc::now()),
    })
    .on_conflict(
        OnConflict::column(settings::Column::Id)
            .update_column(settings::Column::Data)
            .to_owned(),
    )
    .exec_without_returning(db.db.as_ref())
    .await
    .unwrap();
    let project = new_project("closed").await.unwrap();
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let access = service.deployment_api_access(project.id).await.unwrap();
    assert_eq!(access.mode, DeploymentApiAccess::NoToken);
    assert!(access.permissions.is_empty());
    let deploy = || service.get_or_create_deployment_token(project.id, Some(environment), None);
    assert!(matches!(
        deploy().await.unwrap(),
        DeploymentTokenForDeploy::TurnedOff
    ));
    assert!(
        issued(
            service
                .get_or_create_telemetry_token(project.id, environment)
                .await
                .unwrap()
        )
        .can_write_telemetry
    );

    service
        .set_deployment_api_access(
            project.id,
            choose(
                DeploymentApiAccess::Features,
                &[DeploymentApiFeature::Flags],
            ),
        )
        .await
        .unwrap();
    let token = issued(deploy().await.unwrap());
    assert_eq!(
        permissions(&service, project.id, token.token_id).await,
        ["flags:read", "events:write"]
    );
}

/// A project from before the choice behaves as before: full access.
#[tokio::test]
async fn a_project_that_never_chose_has_full_access() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let access = service.deployment_api_access(project.id).await.unwrap();
    assert_eq!(access.mode, DeploymentApiAccess::Full);
    assert!(!access.chosen);
    assert_eq!(access.permissions, ["*"]);
    let token = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    assert!(token.can_upload_source_maps);
    assert_eq!(
        permissions(&service, project.id, token.token_id).await,
        ["*"]
    );
}

/// Narrowing reaches the token running apps hold, and nothing but it.
#[tokio::test]
async fn a_choice_reaches_the_injected_token_at_once_and_no_other() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let token = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    let personal = service
        .create_token(
            project.id,
            Some(1),
            CreateDeploymentTokenRequest {
                name: "mine".to_string(),
                environment_id: None,
                deployment_id: None,
                permissions: None,
                expires_at: None,
            },
        )
        .await
        .unwrap();

    let change = service
        .set_deployment_api_access(
            project.id,
            choose(
                DeploymentApiAccess::Features,
                &[DeploymentApiFeature::Flags],
            ),
        )
        .await
        .unwrap();
    assert_eq!(change.previous_mode, DeploymentApiAccess::Full);
    assert_eq!(change.updated_tokens, 1);
    assert_eq!(change.access.permissions, ["flags:read", "events:write"]);
    let (_, _, held) = service.validate_token(&token.token).await.unwrap();
    assert_eq!(
        held,
        [
            DeploymentTokenPermission::FlagsRead,
            DeploymentTokenPermission::EventsWrite
        ]
    );
    assert_eq!(permissions(&service, project.id, personal.id).await, ["*"]);

    // The next deploy keeps the same, narrowed token.
    let next = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    assert_eq!(next.token, token.token);
    assert!(!next.can_upload_source_maps);

    // And a token minted from now on starts narrowed.
    service
        .delete_token(project.id, token.token_id)
        .await
        .unwrap();
    let minted = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    assert!(!minted.can_upload_source_maps);
    assert_eq!(
        permissions(&service, project.id, minted.token_id).await,
        ["flags:read", "events:write"]
    );
}

#[tokio::test]
async fn no_token_is_injected_or_minted_when_the_project_gives_none() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    service
        .set_deployment_api_access(project.id, choose(DeploymentApiAccess::NoToken, &[]))
        .await
        .unwrap();
    assert!(matches!(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
        DeploymentTokenForDeploy::TurnedOff
    ));
    assert!(matches!(
        service
            .find_token_to_inject(project.id, Some(environment))
            .await
            .unwrap(),
        Some(DeploymentTokenForDeploy::TurnedOff)
    ));
    assert_eq!(
        service.list_tokens(project.id, 1, 10).await.unwrap().total,
        0
    );

    // Its telemetry still has a way in.
    let telemetry = issued(
        service
            .get_or_create_telemetry_token(project.id, environment)
            .await
            .unwrap(),
    );
    let (_, scope, held) = service.validate_token(&telemetry.token).await.unwrap();
    assert_eq!(scope, Some(environment));
    assert_eq!(held, [DeploymentTokenPermission::EventsWrite]);
}

/// Widening the project's access never brings back a token its owner revoked.
#[tokio::test]
async fn a_revoked_token_stays_revoked_whatever_is_chosen() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let token = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    service.revoke_token_by_id(token.token_id).await.unwrap();
    for request in [
        choose(DeploymentApiAccess::NoToken, &[]),
        choose(DeploymentApiAccess::Full, &[]),
    ] {
        service
            .set_deployment_api_access(project.id, request)
            .await
            .unwrap();
        assert!(service.validate_token(&token.token).await.is_err());
        // Said to be stopped with either choice, so that a deploy leaves the
        // exporter headers the project set itself alone.
        assert!(matches!(
            service
                .get_or_create_deployment_token(project.id, Some(environment), None)
                .await
                .unwrap(),
            DeploymentTokenForDeploy::Withheld { .. }
        ));
        assert!(matches!(
            service
                .find_token_to_inject(project.id, Some(environment))
                .await
                .unwrap(),
            Some(DeploymentTokenForDeploy::Withheld { .. })
        ));
    }
}

/// One telemetry token per environment, reused, never handed out as the API
/// token, held to telemetry, and withheld once its owner deactivates it.
#[tokio::test]
async fn the_telemetry_token_is_its_own_and_only_sends_telemetry() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    assert!(service
        .find_telemetry_token(project.id, environment)
        .await
        .unwrap()
        .is_none());
    let (first, second) = tokio::join!(
        service.get_or_create_telemetry_token(project.id, environment),
        service.get_or_create_telemetry_token(project.id, environment),
    );
    let (first, second) = (issued(first.unwrap()), issued(second.unwrap()));
    assert_eq!(first.token, second.token);
    assert!(!first.can_upload_source_maps);

    let row = service.get_token(project.id, first.token_id).await.unwrap();
    assert_eq!(row.managed_purpose.as_deref(), Some(MANAGED_TELEMETRY));
    assert!(!row.auto_injected);
    assert!(
        row.expires_at.is_some(),
        "a release before `auto_injected` injects a token without an expiry as the API token"
    );

    let api = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    assert_ne!(api.token, first.token);

    // Nor does the project's choice widen it, nor an edit.
    service
        .set_deployment_api_access(project.id, choose(DeploymentApiAccess::Full, &[]))
        .await
        .unwrap();
    assert_eq!(
        permissions(&service, project.id, first.token_id).await,
        ["events:write"]
    );
    let widened = service
        .update_token(
            project.id,
            first.token_id,
            UpdateDeploymentTokenRequest {
                permissions: Some(vec!["*".to_string()]),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(
        widened,
        Err(DeploymentTokenServiceError::ManagedTokenPermissions { .. })
    ));

    service
        .update_token(
            project.id,
            first.token_id,
            UpdateDeploymentTokenRequest {
                is_active: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        service
            .get_or_create_telemetry_token(project.id, environment)
            .await
            .unwrap(),
        DeploymentTokenForDeploy::Withheld { .. }
    ));
}

#[tokio::test]
async fn a_choice_that_means_nothing_or_a_missing_project_is_refused() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    assert!(matches!(
        service
            .set_deployment_api_access(project.id, choose(DeploymentApiAccess::Features, &[]))
            .await,
        Err(DeploymentTokenServiceError::NoApiFeatureChosen { project_id }) if project_id == project.id
    ));
    assert!(matches!(
        service
            .set_deployment_api_access(
                project.id,
                choose(DeploymentApiAccess::Full, &[DeploymentApiFeature::Ai]),
            )
            .await,
        Err(DeploymentTokenServiceError::ApiFeaturesWithoutFeatureAccess { mode: "full", .. })
    ));
    let missing = project.id + 1_000;
    for result in [
        service
            .set_deployment_api_access(missing, choose(DeploymentApiAccess::Full, &[]))
            .await
            .map(|change| change.access),
        service.deployment_api_access(missing).await,
    ] {
        assert!(matches!(
            result,
            Err(DeploymentTokenServiceError::ProjectNotFound { project_id }) if project_id == missing
        ));
    }
    assert!(
        !service
            .deployment_api_access(project.id)
            .await
            .unwrap()
            .chosen
    );
}

/// The features a project left a record of using are offered, and another
/// project's are not.
#[tokio::test]
async fn used_features_are_the_projects_own() {
    use temps_entities::{feature_flags, projects};
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let other = projects::ActiveModel {
        id: sea_orm::ActiveValue::NotSet,
        slug: Set(format!("other-{}", uuid::Uuid::new_v4())),
        ..project.clone().into()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    feature_flags::ActiveModel {
        project_id: Set(project.id),
        key: Set("beta".to_string()),
        value_type: Set("bool".to_string()),
        default_value: Set(serde_json::json!(false)),
        salt: Set("salt".to_string()),
        client_visible: Set(false),
        ..Default::default()
    }
    .insert(db.db.as_ref())
    .await
    .unwrap();
    assert!(service
        .deployment_api_access(other.id)
        .await
        .unwrap()
        .used_features
        .is_empty());
    let access = service.deployment_api_access(project.id).await.unwrap();
    assert_eq!(access.used_features, [DeploymentApiFeature::Flags]);
}

/// A telemetry token stored with a key that is lost is not a dead end: the next
/// deployment gets a new one, and running ones go on sending with theirs.
#[tokio::test]
async fn a_telemetry_token_nothing_reads_any_more_is_replaced() {
    let Some((db, earlier, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "one")
        .await
        .0
        .id;
    let neighbour = environment_with_deployment(&db, project.id, "other")
        .await
        .0
        .id;
    let telemetry = async |service: &DeploymentTokenService, environment| {
        service
            .get_or_create_telemetry_token(project.id, environment)
            .await
    };
    let lost = issued(telemetry(&earlier, environment).await.unwrap());

    let encryption = Arc::new(EncryptionService::new(&"c".repeat(64)).unwrap());
    let service = DeploymentTokenService::new(db.connection_arc(), encryption.clone());
    let own = issued(telemetry(&service, neighbour).await.unwrap());
    // Another key may still open it, so it stays.
    telemetry(&service, environment).await.unwrap_err();

    // A start puts the key on record: it opens what somebody entered.
    db.execute_sql(&format!(
        "INSERT INTO notification_providers \
         (name, provider_type, config, enabled, created_at, updated_at) \
         VALUES ('mail', 'email', '{}', true, now(), now())",
        encryption.encrypt_string("{}").unwrap()
    ))
    .await
    .unwrap();
    let provider = Arc::new(encryption.local_key_provider());
    temps_config::data_keys::DataKeys::new(db.connection_arc(), encryption, provider)
        .ensure_derivation_key()
        .await
        .expect("the server starts");

    let new = issued(telemetry(&service, environment).await.unwrap());
    assert_ne!(new.token_id, lost.token_id);
    assert!(new.can_write_telemetry);
    let again = issued(telemetry(&service, environment).await.unwrap());
    assert_eq!(again.token_id, new.token_id);
    for token in [&lost.token, &new.token, &own.token] {
        service.validate_token(token).await.expect("it still sends");
    }
    let same = issued(telemetry(&service, neighbour).await.unwrap());
    assert_eq!(same.token_id, own.token_id);

    // The one that was replaced is still in running deployments, so it cannot
    // be given more either.
    let replaced = service.get_token(project.id, lost.token_id).await.unwrap();
    assert_eq!(
        replaced.managed_purpose.as_deref(),
        Some(MANAGED_TELEMETRY_REPLACED)
    );
    let widened = service
        .update_token(
            project.id,
            lost.token_id,
            UpdateDeploymentTokenRequest {
                permissions: Some(vec!["*".to_string()]),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(
        widened,
        Err(DeploymentTokenServiceError::ManagedTokenPermissions { .. })
    ));
}

/// A telemetry token is read again by later deploys. With a key that opens
/// nothing people entered it is not made, like the API token: the right key could
/// not read it.
#[tokio::test]
async fn no_telemetry_token_is_made_with_a_key_that_does_not_fit() {
    let Some((db, _, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "one")
        .await
        .0
        .id;
    let encryption = Arc::new(EncryptionService::new(&"c".repeat(64)).unwrap());
    encryption.set_saves(temps_core::saves::Saves::OnlyMadeByTemps);
    let service = DeploymentTokenService::new(db.connection_arc(), encryption);
    let refused = service
        .get_or_create_telemetry_token(project.id, environment)
        .await
        .unwrap_err();
    assert!(refused.is_refused_by_key(), "{refused}");
    assert!(service
        .find_telemetry_token(project.id, environment)
        .await
        .unwrap()
        .is_none());
}

/// Choosing no access asks nobody for a second factor, so it adds nothing to a
/// token its owner narrowed. Another project's token is left alone.
#[tokio::test]
async fn no_access_gives_a_narrowed_token_nothing_it_did_not_have() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let token = issued(
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap(),
    );
    for (held, expected) in [
        (vec!["flags:read"], vec![]),
        (vec!["flags:read", "events:write"], vec!["events:write"]),
        (vec!["*"], vec!["events:write"]),
    ] {
        // Its owner narrows it while the project allows everything.
        service
            .set_deployment_api_access(project.id, choose(DeploymentApiAccess::Full, &[]))
            .await
            .unwrap();
        service
            .update_token(
                project.id,
                token.token_id,
                UpdateDeploymentTokenRequest {
                    permissions: Some(held.iter().map(|name| name.to_string()).collect()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        service
            .set_deployment_api_access(project.id, choose(DeploymentApiAccess::NoToken, &[]))
            .await
            .unwrap();
        assert_eq!(
            permissions(&service, project.id, token.token_id).await,
            expected,
            "{held:?}"
        );
    }
}

/// A release from before the choice mints a token with full access, also for a
/// project that chose less. The next deploy of this one holds it to the choice.
#[tokio::test]
async fn a_token_an_older_release_made_is_held_to_the_choice() {
    let Some((db, service, project)) = setup_test_env().await else {
        return;
    };
    let environment = environment_with_deployment(&db, project.id, "production")
        .await
        .0
        .id;
    let deploy = async || {
        service
            .get_or_create_deployment_token(project.id, Some(environment), None)
            .await
            .unwrap()
    };
    let token = issued(deploy().await);
    let give = async |permissions: serde_json::Value| {
        DeploymentTokenActiveModel {
            id: Set(token.token_id),
            permissions: Set(Some(permissions)),
            ..Default::default()
        }
        .update(db.connection_arc().as_ref())
        .await
        .unwrap();
    };
    let flags = [DeploymentApiFeature::Flags];
    for (mode, features, made_with, expected) in [
        (
            DeploymentApiAccess::Features,
            &flags[..],
            serde_json::json!(["*"]),
            vec!["flags:read", "events:write"],
        ),
        // What its owner took away stays away.
        (
            DeploymentApiAccess::Features,
            &flags[..],
            serde_json::json!(["flags:read", "kv:read"]),
            vec!["flags:read"],
        ),
        (
            DeploymentApiAccess::Full,
            &flags[..0],
            serde_json::json!(["kv:read"]),
            vec!["kv:read"],
        ),
    ] {
        service
            .set_deployment_api_access(project.id, choose(mode, features))
            .await
            .unwrap();
        give(made_with).await;
        let next = issued(deploy().await);
        assert_eq!(next.token, token.token);
        assert_eq!(next.can_write_telemetry, expected.contains(&"events:write"));
        assert!(!next.can_upload_source_maps);
        assert_eq!(
            permissions(&service, project.id, token.token_id).await,
            expected
        );
    }

    // Without access none is injected, and running apps keep only telemetry.
    service
        .set_deployment_api_access(project.id, choose(DeploymentApiAccess::NoToken, &[]))
        .await
        .unwrap();
    give(serde_json::json!(["*"])).await;
    assert!(matches!(
        deploy().await,
        DeploymentTokenForDeploy::TurnedOff
    ));
    assert_eq!(
        permissions(&service, project.id, token.token_id).await,
        ["events:write"]
    );
}

/// The project's choice is what its apps can do, so their token cannot be given
/// more by editing it. Taking away, and a token somebody made, are not held to it.
#[tokio::test]
async fn editing_the_injected_token_cannot_go_beyond_the_choice() {
    let Some((_db, service, project)) = setup_test_env().await else {
        return;
    };
    let token = issued(
        service
            .get_or_create_deployment_token(project.id, None, None)
            .await
            .unwrap(),
    );
    let personal = service
        .create_token(
            project.id,
            Some(1),
            CreateDeploymentTokenRequest {
                name: "mine".to_string(),
                environment_id: None,
                deployment_id: None,
                permissions: Some(vec!["flags:read".to_string()]),
                expires_at: None,
            },
        )
        .await
        .unwrap();
    service
        .set_deployment_api_access(
            project.id,
            choose(
                DeploymentApiAccess::Features,
                &[DeploymentApiFeature::Flags],
            ),
        )
        .await
        .unwrap();
    let edit = async |id: i32, names: &[&str]| {
        service
            .update_token(
                project.id,
                id,
                UpdateDeploymentTokenRequest {
                    permissions: Some(names.iter().map(|name| name.to_string()).collect()),
                    ..Default::default()
                },
            )
            .await
    };
    for beyond in [&["*"][..], &["flags:read", "kv:read"]] {
        let refused = edit(token.token_id, beyond).await.unwrap_err();
        assert!(
            matches!(
                refused,
                DeploymentTokenServiceError::BeyondApiAccess { token_id, .. }
                    if token_id == token.token_id
            ),
            "{refused:?}"
        );
        assert_eq!(refused.to_problem().status_code, StatusCode::BAD_REQUEST);
    }
    edit(token.token_id, &["events:write"]).await.unwrap();
    edit(token.token_id, &["flags:read", "events:write"])
        .await
        .unwrap();
    edit(personal.id, &["*"]).await.unwrap();
}
