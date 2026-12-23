// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::{authority::AuthorityStore, broker::UnavailableTokenlessBroker, vault_types::*};
use temps_core::{secret_string::SecretString, NoopAuditLogger};
use temps_service_access_runtime::{HostAudit, WorkerControl};

fn request() -> CreateAccessSession {
    CreateAccessSession {
        authorized_link_id: None,
        request_id: Uuid::new_v4(),
        bundle_id: "bundle_test".into(),
        bundle_version: 1,
        consumer: AccessSessionConsumer::Sandbox {
            sandbox_id: "sbx_session".into(),
        },
        ttl_seconds: 60,
        services: vec![SessionServiceVersion {
            service_id: "svc_test".into(),
            version: 1,
        }],
    }
}
#[test]
fn session_requires_a_specific_consumer_bounded_lifetime_and_exact_versions() {
    let valid = request();
    assert!(validate(&valid).is_ok());
    for ttl in [0, 59, 86401] {
        let mut v = valid.clone();
        v.ttl_seconds = ttl;
        assert!(validate(&v).is_err());
    }
    let mut v = valid.clone();
    v.services.push(v.services[0].clone());
    assert!(validate(&v).is_err());
    let mut v = valid.clone();
    v.consumer = AccessSessionConsumer::Sandbox {
        sandbox_id: String::new(),
    };
    assert!(validate(&v).is_err());
    let mut v = valid.clone();
    v.request_id = Uuid::nil();
    assert!(validate(&v).is_err());
    let mut v = valid.clone();
    v.services.clear();
    assert!(validate(&v).is_err());
    let mut v = valid;
    v.services = (0..17)
        .map(|n| SessionServiceVersion {
            service_id: format!("s{n}"),
            version: 1,
        })
        .collect();
    assert!(validate(&v).is_err());
    assert!(serde_json::from_value::<AccessSessionConsumer>(
        serde_json::json!({"kind":"project","project_id":1})
    )
    .is_err());
}
#[tokio::test]
async fn session_database_errors_are_contextual_and_do_not_leak_driver_data() {
    let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
        .append_query_errors([sea_orm::DbErr::Custom("private driver detail".into())])
        .into_connection();
    let service = ServiceAccessService::new(
        Arc::new(db),
        super::super::tests::encryption(),
        Arc::new(UnavailableTokenlessBroker),
    );
    let error = service
        .list_sessions(42, 1, false, AccessSessionQuery::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("42"));
    assert!(error.to_string().contains("find project"));
    assert!(!error.to_string().contains("private driver"));
}
#[tokio::test]
async fn sessions_are_atomic_scoped_expiring_revocable_and_retry_safe() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping Vault sessions: Docker unavailable");
        return;
    }
    let mut test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    db.execute_unprepared("INSERT INTO users (id,name,email) VALUES (9701,'Session user','session@example.com'),(9702,'Other user','other@example.com'); INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9701,'Session tests','repo','owner','/','main','nodejs','session-tests',now(),now()),(9702,'Other project','repo','owner','/','main','nodejs','other-session-tests',now(),now()); INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend) VALUES (9701,'sbx_session','session',9701,9701,'running','docker'),(9702,'sbx_other','other',9702,9702,'running','docker')").await.unwrap();
    let encryption = super::super::tests::encryption();
    let service = ServiceAccessService::new(
        db.clone(),
        encryption.clone(),
        Arc::new(UnavailableTokenlessBroker),
    );
    let vault = service
        .save_vault(
            9701,
            None,
            SaveAccessVault {
                name: "Work".into(),
                service_ids: vec![],
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let mut ids = Vec::new();
    for index in 0..16 {
        let v = service
            .save_service(
                9701,
                None,
                SaveAccessService {
                    vault_id: Some(vault.id.clone()),
                    name: format!("API {index}"),
                    policy: SandboxAccessPolicy {
                        provider: None,
                        origin: "https://api.example.com".into(),
                        path_prefixes: vec!["/v1".into()],
                        methods: vec![AccessMethod::Get],
                        github_repository: None,
                        delivery: None,
                        log_path: false,
                    },
                    max_ttl_seconds: 900,
                    enabled: true,
                    credential: Some(SecretString::new("fixture-token")),
                    clear_credential: false,
                    expected_version: None,
                },
            )
            .await
            .unwrap();
        ids.push(v.id);
    }
    let bundle = service
        .save_bundle(
            9701,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Read APIs".into(),
                service_ids: ids.clone(),
                ttl_seconds: 300,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let worker = WorkerControl::new(Arc::new(HostAudit));
    AuthorityStore::new(db.clone(), encryption, Arc::new(NoopAuditLogger))
        .register(None, &worker.identity())
        .await
        .unwrap();
    let observed = HostObservation {
        worker: worker.identity(),
        incarnation: Uuid::new_v4(),
        node_id: None,
        container_id: "immutable-session-container".into(),
        container_name: "temps-sandbox-session".into(),
        backend: "docker".into(),
    };
    let mut input = request();
    input.bundle_id = bundle.id.clone();
    input.services = ids
        .iter()
        .map(|id| SessionServiceVersion {
            service_id: id.clone(),
            version: 1,
        })
        .collect();
    let issue = |input: CreateAccessSession, observed: HostObservation| {
        service.authorize_session(9701, &vault.id, 9701, false, input, observed)
    };
    let mut wrong = input.clone();
    wrong.ttl_seconds = 301;
    assert!(issue(wrong, observed.clone()).await.is_err());
    let mut wrong = input.clone();
    wrong.bundle_version = 2;
    assert!(issue(wrong, observed.clone()).await.is_err());
    let mut wrong = input.clone();
    wrong.services.pop();
    assert!(issue(wrong, observed.clone()).await.is_err());
    let mut wrong = input.clone();
    wrong.consumer = AccessSessionConsumer::Sandbox {
        sandbox_id: "sbx_other".into(),
    };
    assert!(issue(wrong, observed.clone()).await.is_err());
    assert!(service
        .authorize_session(
            9701,
            &vault.id,
            9702,
            false,
            input.clone(),
            observed.clone()
        )
        .await
        .is_err());
    // Every selected version must pass validation before any grant is persisted.
    let mut wrong = input.clone();
    wrong.services[1].version = 2;
    assert!(issue(wrong, observed.clone()).await.is_err());
    assert_eq!(grants::Entity::find().count(db.as_ref()).await.unwrap(), 0);
    assert_eq!(
        sessions::Entity::find().count(db.as_ref()).await.unwrap(),
        0
    );
    let issued = issue(input.clone(), observed.clone()).await.unwrap();
    assert_eq!(issued.status, AccessSessionStatus::Issued);
    assert_eq!((issued.expires_at - issued.created_at).num_seconds(), 60);
    let runtime = temps_entities::sandbox_access_runtimes::Entity::find_by_id(observed.incarnation)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime.desired_version, 1,
        "the entire bundle queues one policy delivery"
    );
    let mut excess = input.clone();
    excess.request_id = Uuid::new_v4();
    assert!(issue(excess, observed.clone()).await.is_err());
    assert_eq!(
        sessions::Entity::find().count(db.as_ref()).await.unwrap(),
        1
    );
    assert_batched_session_query_budget(db.as_ref(), &input, &observed, &issued.id).await;
    let retry = issue(input.clone(), observed.clone()).await.unwrap();
    assert_eq!(issued.id, retry.id);
    assert_eq!(issued.expires_at, retry.expires_at);
    assert_eq!(grants::Entity::find().count(db.as_ref()).await.unwrap(), 16);
    let detail = service
        .get_session(9701, &issued.id, 9701, false)
        .await
        .unwrap();
    assert_eq!(detail.grants.len(), 16);
    assert!(detail
        .grants
        .iter()
        .all(|g| g.expires_at == issued.expires_at
            && !g.connected
            && g.enforcement == GrantEnforcement::Pending));
    assert!(service
        .get_session(9701, &issued.id, 9702, false)
        .await
        .is_err());
    assert!(service
        .get_session(9702, &issued.id, 9701, true)
        .await
        .is_err());
    assert_eq!(
        service
            .list_sessions(9701, 9702, false, AccessSessionQuery::default())
            .await
            .unwrap()
            .total,
        0
    );
    assert_eq!(
        service
            .list_sessions(
                9701,
                9701,
                false,
                AccessSessionQuery {
                    vault_id: Some(vault.id.clone()),
                    sandbox_id: Some("sbx_session".into()),
                    ..Default::default()
                }
            )
            .await
            .unwrap()
            .total,
        1
    );
    let mut changed_retry = input.clone();
    changed_retry.ttl_seconds = 61;
    assert!(issue(changed_retry, observed.clone()).await.is_err());
    assert!(service
        .revoke_session(9701, &issued.id, 9702, false)
        .await
        .is_err());
    let revoked = service
        .revoke_session(9701, &issued.id, 9701, false)
        .await
        .unwrap();
    assert_eq!(revoked.status, AccessSessionStatus::Revoked);
    assert_eq!(
        service
            .revoke_session(9701, &issued.id, 9701, false)
            .await
            .unwrap()
            .revoked_at,
        revoked.revoked_at
    );
    assert!(service
        .get_session(9701, &issued.id, 9701, false)
        .await
        .unwrap()
        .grants
        .iter()
        .all(|g| g.revoked_at.is_some() && !g.connected));
    assert_eq!(
        issue(input.clone(), observed.clone()).await.unwrap().status,
        AccessSessionStatus::Revoked
    );
    // Time projection changes state at the hard deadline without a scheduler tick.
    let mut row = sessions::Entity::find_by_id(&issued.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    row.revoked_at = None;
    assert_eq!(
        response(row.clone(), row.expires_at).status,
        AccessSessionStatus::Expired
    );
    test.cleanup().await;
}

/// ADR-131 phase 2: a session and its grants reference their consumer, and
/// what was approved is read from the recorded revisions, not from the copies
/// the rows carry or from the live bundle and vault rows.
#[tokio::test]
async fn sessions_reference_their_consumer_and_read_approved_revisions() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping Vault session references: Docker unavailable");
        return;
    }
    let mut test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    db.execute_unprepared("INSERT INTO users (id,name,email) VALUES (9711,'Revision user','session-revisions@example.com'); INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9711,'Revision tests','repo','owner','/','main','nodejs','session-revision-tests',now(),now()); INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend) VALUES (9711,'sbx_revisions','revisions',9711,9711,'running','docker')").await.unwrap();
    let encryption = super::super::tests::encryption();
    let service = ServiceAccessService::new(
        db.clone(),
        encryption.clone(),
        Arc::new(UnavailableTokenlessBroker),
    );
    let vault = service
        .save_vault(
            9711,
            None,
            SaveAccessVault {
                name: "Revisions".into(),
                service_ids: vec![],
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let mut ids = Vec::new();
    for index in 0..2 {
        let saved = service
            .save_service(
                9711,
                None,
                SaveAccessService {
                    vault_id: Some(vault.id.clone()),
                    name: format!("API {index}"),
                    policy: SandboxAccessPolicy {
                        provider: None,
                        origin: "https://api.example.com".into(),
                        path_prefixes: vec!["/v1".into()],
                        methods: vec![AccessMethod::Get],
                        github_repository: None,
                        delivery: None,
                        log_path: false,
                    },
                    max_ttl_seconds: 900,
                    enabled: true,
                    credential: Some(SecretString::new("fixture-token")),
                    clear_credential: false,
                    expected_version: None,
                },
            )
            .await
            .unwrap();
        ids.push(saved.id);
    }
    let bundle = service
        .save_bundle(
            9711,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Approved name".into(),
                service_ids: ids.clone(),
                ttl_seconds: 300,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let worker = WorkerControl::new(Arc::new(HostAudit));
    AuthorityStore::new(db.clone(), encryption, Arc::new(NoopAuditLogger))
        .register(None, &worker.identity())
        .await
        .unwrap();
    let observed = HostObservation {
        worker: worker.identity(),
        incarnation: Uuid::new_v4(),
        node_id: None,
        container_id: "immutable-revision-container".into(),
        container_name: "temps-sandbox-revisions".into(),
        backend: "docker".into(),
    };
    let mut input = request();
    input.bundle_id = bundle.id.clone();
    input.consumer = AccessSessionConsumer::Sandbox {
        sandbox_id: "sbx_revisions".into(),
    };
    input.services = ids
        .iter()
        .map(|id| SessionServiceVersion {
            service_id: id.clone(),
            version: 1,
        })
        .collect();
    let issued = service
        .authorize_session(
            9711,
            &vault.id,
            9711,
            false,
            input.clone(),
            observed.clone(),
        )
        .await
        .unwrap();

    // The session and every grant name the sandbox's consumer row.
    let row = sessions::Entity::find_by_id(&issued.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        row.access_consumer_id.as_deref(),
        Some("consumer_sandbox_9711")
    );
    let held = grants::Entity::find()
        .filter(grants::Column::Id.is_in(row.grant_ids.clone()))
        .all(db.as_ref())
        .await
        .unwrap();
    assert_eq!(held.len(), 2);
    assert!(held
        .iter()
        .all(|g| g.access_consumer_id.as_deref() == Some("consumer_sandbox_9711")));

    // Copies on the rows no longer answer what was approved: the bundle name
    // and each grant's policy come from the revisions they reference.
    db.execute_unprepared(&format!(
        r#"UPDATE access_sessions SET bundle_name='Stale copy' WHERE id='{}';
           UPDATE access_grants SET policy_snapshot='{{"origin":"https://copy.invalid","path_prefixes":["/"],"methods":["GET"]}}'"#,
        issued.id
    ))
    .await
    .unwrap();
    let detail = service
        .get_session(9711, &issued.id, 9711, false)
        .await
        .unwrap();
    assert_eq!(detail.session.bundle_name, "Approved name");
    assert!(detail
        .grants
        .iter()
        .all(|g| g.policy.origin == "https://api.example.com"));
    let listed = service
        .list_sessions(9711, 9711, false, AccessSessionQuery::default())
        .await
        .unwrap();
    assert_eq!(listed.items[0].bundle_name, "Approved name");
    // An identical retry returns the same record, named as reads name it.
    let retried = service
        .authorize_session(9711, &vault.id, 9711, false, input, observed)
        .await
        .unwrap();
    assert_eq!(retried.id, issued.id);
    assert_eq!(retried.bundle_name, "Approved name");

    // Renaming the bundle is a new revision; the session keeps the name it
    // was approved under.
    service
        .save_bundle(
            9711,
            &vault.id,
            Some(bundle.id.clone()),
            SaveAccessBundle {
                name: "Renamed later".into(),
                service_ids: ids.clone(),
                ttl_seconds: 300,
                expected_version: Some(1),
            },
        )
        .await
        .unwrap();
    let listed = service
        .list_sessions(9711, 9711, false, AccessSessionQuery::default())
        .await
        .unwrap();
    assert_eq!(listed.items[0].bundle_name, "Approved name");

    // Until the foundation copy is complete a missing membership row means
    // "not copied yet": the vault's own list still holds the service, so a
    // bundle naming it saves.
    let drop_membership = format!(
        "DELETE FROM access_vault_services WHERE vault_id='{}' AND service_id='{}'",
        vault.id, ids[1]
    );
    db.execute_unprepared(&drop_membership).await.unwrap();
    service
        .save_bundle(
            9711,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Saved while copying".into(),
                service_ids: vec![ids[1].clone()],
                ttl_seconds: 300,
                expected_version: None,
            },
        )
        .await
        .unwrap();

    // Once the copy is complete vault membership is read from its rows: a
    // bundle can only hold a service that is a member there.
    temps_migrations::backfill_access_foundation(db.as_ref())
        .await
        .unwrap();
    db.execute_unprepared(&drop_membership).await.unwrap();
    let refused = service
        .save_bundle(
            9711,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Needs a member".into(),
                service_ids: vec![ids[1].clone()],
                ttl_seconds: 300,
                expected_version: None,
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            refused,
            AccessError::Validation {
                field: "service_ids",
                ..
            }
        ),
        "{refused}"
    );

    // Revocation answers with the approved name too, the first time and on
    // a repeated request.
    let revoked = service
        .revoke_session(9711, &issued.id, 9711, false)
        .await
        .unwrap();
    assert!(revoked.revoked_at.is_some());
    assert_eq!(revoked.bundle_name, "Approved name");
    let again = service
        .revoke_session(9711, &issued.id, 9711, false)
        .await
        .unwrap();
    assert_eq!(again.bundle_name, "Approved name");
    test.cleanup().await;
}

/// The approved bundle name is display only: a revocation whose name lookup
/// fails still commits, ends the grants, and answers with the session's copy.
#[tokio::test]
async fn revocation_commits_when_the_approved_name_cannot_be_read() {
    if !temps_test_utils::external_database_configured()
        && !temps_test_utils::docker_available().await
    {
        eprintln!("Skipping Vault session name fallback: Docker unavailable");
        return;
    }
    let mut test = temps_test_utils::TestDatabase::with_migrations()
        .await
        .unwrap();
    let db = test.connection_arc();
    db.execute_unprepared("INSERT INTO users (id,name,email) VALUES (9712,'Fallback user','session-fallback@example.com'); INSERT INTO projects (id,name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) VALUES (9712,'Fallback tests','repo','owner','/','main','nodejs','session-fallback-tests',now(),now()); INSERT INTO sandboxes (id,public_id,name,user_id,project_id,status,backend) VALUES (9712,'sbx_fallback','fallback',9712,9712,'running','docker')").await.unwrap();
    let encryption = super::super::tests::encryption();
    let service = ServiceAccessService::new(
        db.clone(),
        encryption.clone(),
        Arc::new(UnavailableTokenlessBroker),
    );
    let vault = service
        .save_vault(
            9712,
            None,
            SaveAccessVault {
                name: "Fallback".into(),
                service_ids: vec![],
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let saved = service
        .save_service(
            9712,
            None,
            SaveAccessService {
                vault_id: Some(vault.id.clone()),
                name: "API".into(),
                policy: SandboxAccessPolicy {
                    provider: None,
                    origin: "https://api.example.com".into(),
                    path_prefixes: vec!["/v1".into()],
                    methods: vec![AccessMethod::Get],
                    github_repository: None,
                    delivery: None,
                    log_path: false,
                },
                max_ttl_seconds: 900,
                enabled: true,
                credential: Some(SecretString::new("fixture-token")),
                clear_credential: false,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let bundle = service
        .save_bundle(
            9712,
            &vault.id,
            None,
            SaveAccessBundle {
                name: "Copied name".into(),
                service_ids: vec![saved.id.clone()],
                ttl_seconds: 300,
                expected_version: None,
            },
        )
        .await
        .unwrap();
    let worker = WorkerControl::new(Arc::new(HostAudit));
    AuthorityStore::new(db.clone(), encryption, Arc::new(NoopAuditLogger))
        .register(None, &worker.identity())
        .await
        .unwrap();
    let observed = HostObservation {
        worker: worker.identity(),
        incarnation: Uuid::new_v4(),
        node_id: None,
        container_id: "fallback-container".into(),
        container_name: "temps-sandbox-fallback".into(),
        backend: "docker".into(),
    };
    let mut input = request();
    input.bundle_id = bundle.id.clone();
    input.consumer = AccessSessionConsumer::Sandbox {
        sandbox_id: "sbx_fallback".into(),
    };
    input.services = vec![SessionServiceVersion {
        service_id: saved.id.clone(),
        version: 1,
    }];
    let issued = service
        .authorize_session(9712, &vault.id, 9712, false, input, observed)
        .await
        .unwrap();

    // Make the revision-name lookup fail; only that query reads this column.
    db.execute_unprepared(
        "ALTER TABLE access_bundle_revisions RENAME COLUMN name TO name_unavailable",
    )
    .await
    .unwrap();
    let revoked = service
        .revoke_session(9712, &issued.id, 9712, false)
        .await
        .unwrap();
    assert!(revoked.revoked_at.is_some());
    assert_eq!(revoked.bundle_name, "Copied name");
    let row = sessions::Entity::find_by_id(&issued.id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(row.revoked_at.is_some(), "the revocation was committed");
    let live = grants::Entity::find()
        .filter(grants::Column::Id.is_in(row.grant_ids.clone()))
        .filter(grants::Column::RevokedAt.is_null())
        .count(db.as_ref())
        .await
        .unwrap();
    assert_eq!(live, 0, "every grant of the session was revoked");
    db.execute_unprepared(
        "ALTER TABLE access_bundle_revisions RENAME COLUMN name_unavailable TO name",
    )
    .await
    .unwrap();
    test.cleanup().await;
}

// Exercise the public session path with a query budget, using the integration
// fixture's real rows. Increasing bundle size must not add database round trips.
async fn assert_batched_session_query_budget(
    db: &DatabaseConnection,
    input: &CreateAccessSession,
    observed: &HostObservation,
    session_id: &str,
) {
    use sea_orm::{DatabaseBackend, MockDatabase, MockExecResult};
    use std::collections::BTreeMap;
    use temps_entities::{access_vaults, sandbox_access_authorities, sandbox_access_runtimes};
    let session = sessions::Entity::find_by_id(session_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let vault = access_vaults::Entity::find_by_id(&session.vault_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let bundle = bundles::Entity::find_by_id(&input.bundle_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let sandbox = sandboxes::Entity::find_by_id(session.sandbox_id.unwrap())
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let authority = sandbox_access_authorities::Entity::find_by_id(observed.worker.boot_id)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let runtime = sandbox_access_runtimes::Entity::find_by_id(observed.incarnation)
        .one(db)
        .await
        .unwrap()
        .unwrap();
    let services = services::Entity::find()
        .filter(services::Column::ProjectId.eq(session.project_id))
        .order_by_asc(services::Column::Id)
        .all(db)
        .await
        .unwrap();
    let scalar = |name: &str, value: sea_orm::Value| BTreeMap::from([(name.to_owned(), value)]);
    let mut counts = Vec::new();
    for size in [2, 16] {
        let selected = services[..size].to_vec();
        let mut request = input.clone();
        request.request_id = Uuid::new_v4();
        request.services = selected
            .iter()
            .map(|s| SessionServiceVersion {
                service_id: s.id.clone(),
                version: s.version,
            })
            .collect();
        let mut bundle = bundle.clone();
        bundle.service_ids = selected.iter().map(|s| s.id.clone()).collect();
        // What the session approves is read from the bundle's revision.
        let revision = temps_entities::access_bundle_revisions::Model {
            bundle_id: bundle.id.clone(),
            revision: bundle.version,
            vault_id: bundle.vault_id.clone(),
            name: bundle.name.clone(),
            ttl_seconds: Some(bundle.ttl_seconds),
            recovered: false,
            services_known: true,
            recorded_at: Utc::now(),
        };
        let revision_services: Vec<_> = selected
            .iter()
            .map(|s| temps_entities::access_bundle_revision_services::Model {
                bundle_id: bundle.id.clone(),
                revision: bundle.version,
                service_id: s.id.clone(),
            })
            .collect();
        let consumer = temps_entities::access_consumers::Model {
            id: format!("consumer_sandbox_{}", sandbox.id),
            kind: "sandbox".into(),
            sandbox_id: Some(sandbox.id),
            api_key_id: None,
            created_at: Utc::now(),
        };
        let mock = MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![scalar("id", session.project_id.into())]])
            .append_query_results([vec![vault.clone()]])
            .append_query_results([vec![sandbox.clone()]])
            .append_query_results([vec![temps_entities::access_vault_links::Model {
                id: "link_fixture".into(),
                vault_id: vault.id.clone(),
                project_id: sandbox.project_id,
                sandbox_id: None,
                access_consumer_id: None,
                created_at: Utc::now(),
                revoked_at: None,
            }]])
            .append_query_results([Vec::<sessions::Model>::new()])
            .append_query_results([vec![bundle]])
            .append_query_results([vec![revision]])
            .append_query_results([revision_services])
            .append_query_results([selected])
            .append_query_results([vec![consumer]])
            .append_query_results([vec![sandbox.clone()]])
            .append_query_results([vec![authority.clone()]])
            .append_query_results([vec![runtime.clone()]])
            .append_query_results([vec![scalar("count", 0_i64.into())]])
            .append_query_results([vec![scalar("desired_version", 2_i64.into())]])
            .append_query_results([vec![session.clone()]])
            .append_exec_results([
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: size as u64,
                },
                MockExecResult {
                    last_insert_id: 0,
                    rows_affected: size as u64,
                },
            ])
            .into_connection();
        let service = ServiceAccessService::new(
            Arc::new(mock),
            super::super::tests::encryption(),
            Arc::new(UnavailableTokenlessBroker),
        )
        .assume_foundation_copied();
        service
            .authorize_session(
                session.project_id,
                &vault.id,
                session.created_by.unwrap(),
                false,
                request,
                observed.clone(),
            )
            .await
            .unwrap();
        let log = Arc::try_unwrap(service.db).unwrap().into_transaction_log();
        let statements: Vec<_> = log.iter().flat_map(|tx| tx.statements()).collect();
        let selects = statements
            .iter()
            .filter(|s| s.sql.starts_with("SELECT"))
            .count();
        // A fixed number of reads, whatever the batch size: the bundle
        // revision, its services and the consumer add three.
        assert!(selects <= 14, "batch {size} used {selects} reads");
        counts.push(statements.len());
    }
    assert_eq!(
        counts[0], counts[1],
        "queries must not grow with service count"
    );
}
