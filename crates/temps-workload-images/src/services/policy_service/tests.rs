// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{ConnectionTrait, DatabaseBackend, MockDatabase};
use temps_test_utils::TestDatabase;

use super::*;

fn row(environment_id: Option<i32>, require_digest: bool) -> image_policies::Model {
    let now = chrono::Utc::now();
    image_policies::Model {
        id: 1,
        environment_id,
        require_digest,
        revision: 1,
        updated_by: None,
        created_at: now,
        updated_at: now,
    }
}

fn change(require_digest: bool, expected_revision: i32) -> PolicyChange {
    PolicyChange {
        require_digest,
        expected_revision,
        updated_by: Some(3),
    }
}

/// The server's rule always applies, an environment can only add one.
#[tokio::test]
async fn an_environment_can_tighten_the_policy_but_not_loosen_it() {
    let server = Some(RuleOrigin::Server);
    let environment = Some(RuleOrigin::Environment { environment_id: 5 });
    for (rows, expected) in [
        (vec![], None),
        (vec![row(None, false)], None),
        (vec![row(None, true)], server),
        (vec![row(Some(5), true)], environment),
        (vec![row(None, true), row(Some(5), false)], server),
        (vec![row(Some(5), true), row(None, false)], environment),
        (vec![row(None, true), row(Some(5), true)], server),
    ] {
        let db = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([rows.clone()])
            .into_connection();
        let rules = ImagePolicyService::new(Arc::new(db))
            .rules(Some(5))
            .await
            .expect("rules");
        assert_eq!(rules.require_digest, expected, "{rows:?}");
    }
}

#[tokio::test]
async fn a_database_error_is_not_an_empty_policy() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_errors([DbErr::Custom("connection lost".into())])
        .into_connection();
    let error = ImagePolicyService::new(Arc::new(db))
        .rules(Some(5))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ImagePolicyError::Database {
                operation: "read",
                ..
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn an_environment_of_another_project_is_not_found() {
    let db = MockDatabase::new(DatabaseBackend::Postgres)
        .append_query_results([Vec::<environments::Model>::new()])
        .into_connection();
    let error = ImagePolicyService::new(Arc::new(db))
        .update(
            PolicyScope::Environment {
                project_id: 2,
                environment_id: 5,
            },
            change(true, 0),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            ImagePolicyError::EnvironmentNotFound {
                project_id: 2,
                environment_id: 5
            }
        ),
        "{error}"
    );
}

/// Against a real database: the unique indexes, the revision check and the
/// cascade are what the service relies on, and a mock has none of them.
#[tokio::test]
async fn the_policy_is_stored_once_per_scope_and_guarded_by_its_revision() {
    let test_db = match TestDatabase::with_migrations().await {
        Ok(db) => db,
        Err(error) => {
            eprintln!("Skipping the image policy database test: {error}");
            return;
        }
    };
    let db = test_db.connection_arc();
    let environment_id = insert_environment(db.as_ref()).await;
    let project_id = 1;
    let service = Arc::new(ImagePolicyService::new(db.clone()));
    let environment = PolicyScope::Environment {
        project_id,
        environment_id,
    };

    assert_eq!(
        service.get(PolicyScope::Server).await.expect("unset"),
        StoredImagePolicy::default()
    );
    assert_eq!(
        service.rules(Some(environment_id)).await.expect("rules"),
        ImageRules::default()
    );

    // Two first writers: one wins, the other is told to reload.
    let (first, second) = tokio::join!(
        service.update(environment, change(true, 0)),
        service.update(environment, change(false, 0)),
    );
    let failures = [&first, &second]
        .iter()
        .filter(|outcome| matches!(outcome, Err(ImagePolicyError::StaleWrite { .. })))
        .count();
    assert_eq!(failures, 1, "{first:?} {second:?}");

    let (before, after) = service
        .update(PolicyScope::Server, change(true, 0))
        .await
        .expect("first server policy");
    assert!(!before.require_digest && after.require_digest);
    assert_eq!(after.revision, 1);
    assert_eq!(
        service
            .rules(Some(environment_id))
            .await
            .expect("rules")
            .require_digest,
        Some(RuleOrigin::Server)
    );

    let (before, after) = service
        .update(PolicyScope::Server, change(false, 1))
        .await
        .expect("second server policy");
    assert!(before.require_digest && !after.require_digest);
    assert_eq!((before.revision, after.revision), (1, 2));
    let stale = service.update(PolicyScope::Server, change(true, 1)).await;
    assert!(
        matches!(stale, Err(ImagePolicyError::StaleWrite { .. })),
        "{stale:?}"
    );

    environments::Entity::delete_by_id(environment_id)
        .exec(db.as_ref())
        .await
        .expect("delete environment");
    let left = image_policies::Entity::find()
        .all(db.as_ref())
        .await
        .expect("rows");
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].environment_id, None);
}

async fn insert_environment(db: &DatabaseConnection) -> i32 {
    db.execute_unprepared(
        "INSERT INTO projects (id, name, slug, repo_name, repo_owner, directory, main_branch, \
             preset, source_type, created_at, updated_at) \
         VALUES (1, 'app', 'app', '', '', '/', 'main', 'dockerfile', 'docker_image', now(), now()); \
         INSERT INTO environments (id, project_id, name, slug, subdomain, host, upstreams, \
             created_at, updated_at) \
         VALUES (1, 1, 'production', 'production', 'app', '', '[]', now(), now());",
    )
    .await
    .expect("project and environment");
    1
}
