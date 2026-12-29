// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the apps of a new project may do in the Temps API, for every way a
//! project is created.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use temps_entities::project_deployment_api_access::{
    self as api_access, DeploymentApiAccess, DeploymentApiFeature, SetDeploymentApiAccessRequest,
};

use super::tests::{
    create_request, create_test_services, migrated_test_database, template_service_request,
    MockJobQueue,
};
use super::*;

async fn stored(db: &temps_database::DbConnection, project_id: i32) -> (String, serde_json::Value) {
    let row = api_access::Entity::find_by_id(project_id)
        .one(db)
        .await
        .unwrap()
        .expect("a new project has its access stored");
    (row.mode.as_str().to_string(), row.features)
}

/// Creates one project each way there is, with nothing said about access.
/// Every importer goes through `create_imported_project`, and the console, the
/// CLI, a Git repository, an upload and the assistant through the first.
async fn create_every_way(service: &ProjectService, round: &str) -> Vec<(&'static str, i32)> {
    let caller = SlugClaimCaller::project_writer();
    let request = create_request(&format!("Created {round}"));
    let created = service.create_project(request).await.unwrap();
    let request = create_request(&format!("Imported {round}"));
    let imported = service
        .create_imported_project(request, false, 1)
        .await
        .unwrap();
    let slug = format!("from-template-{round}");
    let from_template = service
        .create_template_service_as(
            template_service_request(&format!("From Template {round}"), &slug),
            None,
            &caller,
            true,
            None,
            GitSourceGrant::trusted(),
        )
        .await
        .unwrap();
    vec![
        ("created", created.id),
        ("imported", imported.id),
        ("from a template", from_template.id),
    ]
}

#[tokio::test]
async fn a_new_project_follows_the_default_however_it_is_created() {
    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    for (way, project_id) in create_every_way(&service, "default").await {
        assert_eq!(stored(&db, project_id).await.0, "full", "{way}");
    }

    // An administrator who tightens the default reaches every way too.
    temps_entities::settings::Entity::delete_by_id(1)
        .exec(db.as_ref())
        .await
        .unwrap();
    temps_entities::settings::ActiveModel {
        id: Set(1),
        data: Set(serde_json::json!({ "default_deployment_api_access": "none" })),
        created_at: Set(chrono::Utc::now()),
        updated_at: Set(chrono::Utc::now()),
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    for (way, project_id) in create_every_way(&service, "tightened").await {
        assert_eq!(stored(&db, project_id).await.0, "none", "{way}");
    }
}

/// The choice made while creating is stored by the time the first deployment
/// is queued, and one that means nothing creates nothing.
#[tokio::test]
async fn a_project_is_created_with_the_access_asked_for() {
    let Some(test_db) = migrated_test_database().await else {
        return;
    };
    let db = test_db.db.clone();
    let service = create_test_services(db.clone(), Arc::new(MockJobQueue::new())).await;
    let ask = |name: &str, mode, features: &[DeploymentApiFeature]| CreateProjectRequest {
        deployment_api_access: Some(SetDeploymentApiAccessRequest {
            mode,
            features: features.to_vec(),
        }),
        ..create_request(name)
    };

    let project = service
        .create_project(ask(
            "Uses flags",
            DeploymentApiAccess::Features,
            &[DeploymentApiFeature::Kv, DeploymentApiFeature::Flags],
        ))
        .await
        .unwrap();
    assert_eq!(
        stored(&db, project.id).await,
        ("features".to_string(), serde_json::json!(["flags", "kv"]))
    );
    let project = service
        .create_project(ask("Trusted", DeploymentApiAccess::Full, &[]))
        .await
        .unwrap();
    assert_eq!(stored(&db, project.id).await.0, "full");

    let before = projects::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap()
        .len();
    for (mode, features) in [
        (DeploymentApiAccess::Features, vec![]),
        (DeploymentApiAccess::NoToken, vec![DeploymentApiFeature::Kv]),
    ] {
        let refused = service
            .create_project(ask("Unclear", mode, &features))
            .await
            .map(|project| project.id);
        assert!(
            matches!(&refused, Err(ProjectError::InvalidInput(reason)) if reason.contains("Unclear")),
            "{refused:?}"
        );
    }
    let after = projects::Entity::find()
        .all(db.as_ref())
        .await
        .unwrap()
        .len();
    assert_eq!(after, before);
}
