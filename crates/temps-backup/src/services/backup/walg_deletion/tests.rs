// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::super::test_support::*;
use super::*;

async fn fake_helper_docker(
    create_failure: bool,
) -> (
    bollard::Docker,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let deleted = Arc::new(tokio::sync::Notify::new());
    let (server_started, server_release, server_deleted) =
        (started.clone(), release.clone(), deleted.clone());
    tokio::spawn(async move {
        let mut created = false;
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = [0u8; 8192];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            let (status, body) = if request.starts_with("POST ")
                && request.contains("/containers/create")
            {
                server_started.notify_one();
                server_release.notified().await;
                created = true;
                if create_failure {
                    (
                        "500 Internal Server Error",
                        r#"{"message":"ambiguous create response"}"#,
                    )
                } else {
                    ("201 Created", r#"{"Id":"owned-helper-id","Warnings":[]}"#)
                }
            } else if request.starts_with("DELETE ") {
                assert!(created, "a helper must have been committed before removal");
                assert!(
                    request.contains("/containers/owned-helper-id?"),
                    "cleanup must use the immutable owned ID: {request}"
                );
                assert!(request.contains("force=true") && request.contains("v=true"));
                ("204 No Content", "")
            } else if created {
                (
                    "200 OK",
                    r#"{"Id":"owned-helper-id","Name":"/owned-helper","Config":{"Labels":{"temps.backup_cleanup_id":"owned-backup"}}}"#,
                )
            } else {
                ("404 Not Found", r#"{"message":"No such container"}"#)
            };
            let response = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
            if request.starts_with("DELETE ") {
                server_deleted.notify_one();
                break;
            }
        }
    });
    let docker = bollard::Docker::connect_with_http(
        &format!("http://{address}"),
        10,
        bollard::API_DEFAULT_VERSION,
    )
    .unwrap();
    (docker, started, release, deleted)
}

#[tokio::test]
async fn orphan_helper_cancellation_during_create_removes_unstarted_helper() {
    let (docker, started, release, deleted) = fake_helper_docker(false).await;
    let caller = tokio::spawn(create_owned_walg_helper(
        docker,
        "owned-helper".to_string(),
        "owned-backup".to_string(),
        Default::default(),
    ));
    time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .unwrap();
    caller.abort();
    assert!(matches!(caller.await, Err(error) if error.is_cancelled()));
    // Docker commits after the deletion request has been cancelled.
    release.notify_one();
    time::timeout(std::time::Duration::from_secs(10), deleted.notified())
        .await
        .expect("the unstarted helper must be removed after the create reply arrives");
}

#[tokio::test]
async fn orphan_helper_drop_before_start_removes_created_helper() {
    let (docker, _, release, deleted) = fake_helper_docker(false).await;
    release.notify_one();
    let (_, owner) = create_owned_walg_helper(
        docker,
        "owned-helper".to_string(),
        "owned-backup".to_string(),
        Default::default(),
    )
    .await
    .unwrap();
    drop(owner);
    time::timeout(std::time::Duration::from_secs(10), deleted.notified())
        .await
        .expect("Created-state helpers have no idle expiry and require owned cleanup");
}

#[tokio::test]
async fn orphan_helper_ambiguous_create_failure_checks_label_before_cleanup() {
    let (docker, _, release, deleted) = fake_helper_docker(true).await;
    release.notify_one();
    assert!(create_owned_walg_helper(
        docker,
        "owned-helper".to_string(),
        "owned-backup".to_string(),
        Default::default()
    )
    .await
    .is_err());
    time::timeout(std::time::Duration::from_secs(10), deleted.notified())
        .await
        .expect("a committed labelled helper must be removed after an ambiguous create failure");
}

/// Once WAL-G was told to delete, the backup may be gone, so a helper that
/// stops answering must not be reported as "the backup is kept". Before that
/// nothing was deleted, and a service's own container stays retryable.
#[test]
fn a_helper_that_fails_after_the_deletion_began_is_a_partial_deletion() {
    let helper = WalgRunner::Helper {
        container: "temps-walg-cleanup-7",
        hint: None,
    };
    let runtime = "No such container: temps-walg-cleanup-7";

    let before = helper.unavailable("orders-db", "backup-7", runtime);
    assert!(
        matches!(before, BackupError::BackupCleanupUnavailable { .. }),
        "{before:?}"
    );

    let after = helper.unavailable_after_delete(
        "orders-db",
        "backup-7",
        1,
        "removing the WAL that no backup needs any more",
        runtime,
    );
    let message = after.to_string();
    assert!(
        matches!(
            after,
            BackupError::PartialDeletion {
                deleted_objects: 1,
                ..
            }
        ),
        "{message}"
    );
    assert!(message.contains("Delete the backup again"), "{message}");
    assert!(!message.contains("is kept"), "{message}");
    assert!(!message.contains("temps-walg-cleanup-7"), "{message}");

    let service = WalgRunner::Service("temps-postgres-orders-db");
    let busy = service.unavailable_after_delete("orders-db", "backup-7", 1, "cleaning up", "x");
    assert!(
        matches!(
            busy,
            BackupError::ServiceContainerUnavailable {
                deleted_objects: 1,
                ..
            }
        ),
        "{busy:?}"
    );
}

/// Another program can write a delta between two attempts. The next one
/// would delete it too, so it is refused like the first.
#[test]
fn a_delta_that_appears_between_attempts_stops_the_deletion() {
    let full = serde_json::json!({
        "backup_name": "base_000000010000000000000004",
        "user_data": { "temps_backup_id": "backup-7" },
    });
    let alone = serde_json::json!([full]);
    let with_delta = serde_json::json!([
        full,
        { "backup_name": "base_000000010000000000000006_D_000000010000000000000004" },
    ]);

    for attempt in 1..=3 {
        assert!(refuse_delta_before_attempt(attempt, &alone, "backup-7").is_ok());
    }
    let first = refuse_delta_before_attempt(1, &with_delta, "backup-7").unwrap_err();
    assert!(matches!(first, BackupError::Unsupported(_)), "{first:?}");
    let later = refuse_delta_before_attempt(2, &with_delta, "backup-7").unwrap_err();
    assert!(
        matches!(
            &later,
            BackupError::PartialDeletion { deleted_objects: 0, reason, .. }
                if reason.contains("base_000000010000000000000006_D_")
        ),
        "{later:?}"
    );
}

/// A helper that cannot be removed does not hide how far the deletion got,
/// and what the container runtime said stays in the log.
#[test]
fn a_helper_that_cannot_be_removed_keeps_the_count_and_hides_the_runtime() {
    let helper = "temps-backup-cleanup-7";
    let runtime = || bollard::errors::Error::DockerResponseServerError {
        status_code: 500,
        message: "dial unix /run/private.sock: refused".to_string(),
    };
    let partial = |deleted_objects| BackupError::PartialDeletion {
        backup_id: "backup-7".to_string(),
        deleted_objects,
        reason: "archive cleanup failed".to_string(),
    };
    for (result, count, says) in [
        (Ok(()), 1, "the backup itself is gone"),
        (Err(partial(1)), 1, "archive cleanup failed"),
        (Err(partial(0)), 0, "archive cleanup failed"),
    ] {
        let error = helper_not_removed("backup-7", helper, result, &runtime());
        assert!(
            matches!(&error, BackupError::PartialDeletion { deleted_objects, .. }
                if *deleted_objects == count),
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains(says), "{message}");
        for hidden in [helper, "private.sock"] {
            assert!(!message.contains(hidden), "{message}");
        }
    }

    // Nothing was deleted: the error says that the backup is kept, and the
    // caller, who knows whether it was gone before, may have to correct it.
    let unavailable = helper_unavailable("backup-7", "it could not be started", "host-9 is down");
    let error = helper_not_removed("backup-7", helper, Err(unavailable), &runtime());
    assert!(
        matches!(error, BackupError::BackupCleanupUnavailable { .. }),
        "{error:?}"
    );
}

#[test]
fn orphan_walg_cleanup_uses_consistent_retained_identity() {
    let children = vec![
        make_external_service_backup(1, 801, 101),
        make_external_service_backup(2, 801, 101),
    ];
    assert_eq!(
        retained_walg_service_identity(&children, 101, "backup-801").unwrap(),
        ("service-101".to_string(), "postgres".to_string())
    );
    let engine = WalgDeletionEngine::resolve("postgres_walg", "postgres", "backup-801").unwrap();
    assert!(engine
        .validate_repository(
            "s3://bucket/external_services/postgres/service-101/walg",
            "bucket",
            "",
            "service-101",
        )
        .is_ok());
    assert!(engine
        .validate_repository(
            "s3://bucket/external_services/postgres/another-service/walg",
            "bucket",
            "",
            "service-101",
        )
        .is_err());
}

#[test]
fn renamed_live_service_keeps_original_walg_repository_identity() {
    let child = make_external_service_backup(1, 801, 101);
    let identity = deletion_walg_service_identity(
        std::slice::from_ref(&child),
        101,
        "backup-801",
        Some(("renamed-service", "postgres")),
    )
    .unwrap();
    assert_eq!(
        identity,
        ("service-101".to_string(), "postgres".to_string())
    );
    let engine = WalgDeletionEngine::resolve("postgres_walg", &identity.1, "backup-801").unwrap();
    assert!(engine
        .validate_repository(
            "s3://bucket/owned/external_services/postgres/service-101/walg",
            "bucket",
            "owned",
            &identity.0
        )
        .is_ok());
    assert!(engine
        .validate_repository(
            "s3://bucket/owned/external_services/postgres/renamed-service/walg",
            "bucket",
            "owned",
            &identity.0
        )
        .is_err());
    assert!(engine
        .validate_repository(
            "s3://other/owned/external_services/postgres/service-101/walg",
            "bucket",
            "owned",
            &identity.0
        )
        .is_err());
    let mut legacy = child.clone();
    legacy.service_name_snapshot = None;
    legacy.service_type_snapshot = None;
    assert_eq!(
        deletion_walg_service_identity(
            std::slice::from_ref(&legacy),
            101,
            "backup-801",
            Some(("renamed-service", "postgres"))
        )
        .unwrap()
        .0,
        "renamed-service"
    );
    assert!(
        deletion_walg_service_identity(std::slice::from_ref(&legacy), 101, "backup-801", None)
            .is_err()
    );
    legacy.service_type_snapshot = Some("postgres".to_string());
    assert!(deletion_walg_service_identity(
        &[child, legacy],
        101,
        "backup-801",
        Some(("renamed-service", "postgres"))
    )
    .is_err());
}

#[test]
fn orphan_walg_cleanup_refuses_missing_or_conflicting_provenance() {
    let child = make_external_service_backup(1, 801, 101);
    assert!(retained_walg_service_identity(&[], 101, "backup-801").is_err());
    assert!(
        retained_walg_service_identity(std::slice::from_ref(&child), 102, "backup-801").is_err()
    );
    let mut missing = child.clone();
    missing.service_name_snapshot = None;
    assert!(retained_walg_service_identity(&[missing], 101, "backup-801").is_err());
    let mut conflicting = child.clone();
    conflicting.service_type_snapshot = Some("redis".to_string());
    assert!(retained_walg_service_identity(&[child, conflicting], 101, "backup-801").is_err());
}

#[test]
fn walg_deletion_preserves_engine_repository_and_managed_prefix() {
    for (engine, service_type, namespace, by_user_data) in [
        ("postgres_walg", "postgres", "postgres", true),
        ("postgres_cluster", "timescaledb", "postgres", true),
        ("redis", "redis", "redis", false),
        ("mongodb", "mongo", "mongodb", false),
        ("mariadb_physical", "mariadb", "mariadb", false),
    ] {
        let plan = WalgDeletionEngine::resolve(engine, service_type, "backup-fixture").unwrap();
        assert_eq!(plan.deletes_by_user_data(), by_user_data);
        for prefix in ["", "tenant/managed-backups"] {
            let root = build_s3_key(
                prefix,
                &format!("external_services/{namespace}/fixture/walg"),
            );
            assert!(plan
                .validate_repository(&format!("s3://bucket/{root}"), "bucket", prefix, "fixture")
                .is_ok());
            assert!(plan
                .validate_repository(&format!("s3://other/{root}"), "bucket", prefix, "fixture")
                .is_err());
            assert!(plan
                .validate_repository(
                    &format!("s3://bucket/{root}/another"),
                    "bucket",
                    prefix,
                    "fixture"
                )
                .is_err());
            assert!(plan
                .validate_repository(
                    &format!("s3://bucket/{root}"),
                    "bucket",
                    prefix,
                    "other-service"
                )
                .is_err());
        }
    }
    let redis = WalgDeletionEngine::resolve("redis", "redis", "backup-fixture").unwrap();
    assert!(redis
        .validate_repository(
            "s3://bucket/external_services/postgres/fixture/walg",
            "bucket",
            "",
            "fixture"
        )
        .is_err());
}

#[test]
fn walg_deletion_stream_inventory_is_exact_unique_and_path_safe() {
    let target = WalgTargetUserData {
        temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
    };
    let entry = json!({"BackupName":"stream_20260923T120000Z", "UserData":target});
    assert_eq!(
        stream_walg_target_name(&json!([entry.clone()]), &target, WalgDeletionEngine::Redis)
            .unwrap(),
        Some("stream_20260923T120000Z".to_string())
    );
    assert!(stream_walg_target_name(
        &json!([entry.clone(), entry.clone()]),
        &target,
        WalgDeletionEngine::Redis
    )
    .is_err());
    assert_eq!(
        stream_walg_target_name(&json!([]), &target, WalgDeletionEngine::Redis).unwrap(),
        None
    );
    assert!(stream_walg_target_name(&json!({}), &target, WalgDeletionEngine::Redis).is_err());
    assert!(stream_walg_target_name(&json!([{}]), &target, WalgDeletionEngine::Redis).is_err());
    for name in [
        "../other",
        "--all",
        "stream_20269999T999999Z",
        "stream_20260923T120000Z/",
        "stream_20260923T120000Z;rm",
    ] {
        let mut unsafe_entry = entry.clone();
        unsafe_entry["BackupName"] = json!(name);
        assert!(stream_walg_target_name(
            &json!([unsafe_entry]),
            &target,
            WalgDeletionEngine::Redis
        )
        .is_err());
    }
    let mut other = entry.clone();
    other["UserData"]["temps_backup_id"] = json!("00000000-0000-4000-8000-000000000002");
    assert_eq!(
        stream_walg_target_name(
            &json!([other, entry.clone()]),
            &target,
            WalgDeletionEngine::Redis
        )
        .unwrap(),
        Some("stream_20260923T120000Z".to_string())
    );
    let mut augmented = entry;
    augmented["UserData"]["extra"] = json!(true);
    assert!(
        stream_walg_target_name(&json!([augmented]), &target, WalgDeletionEngine::Redis).is_err()
    );
}

/// MariaDB's WAL-G spells the fields its own way; the rules are the same.
#[test]
fn a_mariadb_inventory_is_read_with_its_own_field_names() {
    let target = WalgTargetUserData {
        temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
    };
    let name = "stream_20260923T120000Z";
    let repository = json!([
        {"backup_name": "stream_20260922T120000Z", "user_data": {"temps_backup_id": "00000000-0000-4000-8000-000000000002"}},
        {"backup_name": name, "user_data": target},
    ]);
    assert_eq!(
        stream_walg_target_name(&repository, &target, WalgDeletionEngine::MariaDb).unwrap(),
        Some(name.to_string())
    );
    assert!(stream_walg_target_name(&repository, &target, WalgDeletionEngine::Redis).is_err());
}

#[test]
fn a_full_backup_is_kept_while_a_delta_needs_it() {
    let entry =
        |name: &str, id: &str| json!({"backup_name": name, "user_data": {"temps_backup_id": id}});
    let full = entry("base_000000010000000000000002", "wanted");
    let next = entry("base_000000010000000000000004", "other");
    let delta = |parent: &str| {
        entry(
            &format!("base_000000010000000000000003_D_{parent}"),
            "third",
        )
    };
    let own = delta("000000010000000000000002");
    let others = delta("000000010000000000000004");

    assert!(refuse_walg_delta_parent(&json!([full, next, others]), "wanted").is_ok());
    assert!(refuse_walg_delta_parent(&json!([next]), "wanted").is_ok());
    let error = refuse_walg_delta_parent(&json!([full, own, next]), "wanted").unwrap_err();
    assert!(matches!(error, BackupError::Unsupported(_)), "{error}");
    assert!(error.to_string().contains("_D_"), "{error}");
    // A delta is itself the parent of the next one.
    let chained = entry(
        "base_000000010000000000000005_D_000000010000000000000003",
        "fourth",
    );
    assert!(refuse_walg_delta_parent(&json!([full, own, chained]), "third").is_err());
    // What cannot be read is not deleted from.
    assert!(refuse_walg_delta_parent(&json!({}), "wanted").is_err());
    assert!(refuse_walg_delta_parent(&json!([full, {}]), "wanted").is_err());
}

#[test]
fn a_failed_walg_command_is_reported_without_its_routine_warnings() {
    let output = |exit_code, stderr: &str| crate::engines::postgres_walg::ExecResult {
        exit_code,
        stdout: String::new(),
        stderr: stderr.to_string(),
    };
    assert_eq!(
        walg_failure(&output(
            1,
            "WARNING: X is unknown\nERROR: list folder: InvalidAccessKeyId\n\tstatus code: 403"
        )),
        "WAL-G exited with code 1: ERROR: list folder: InvalidAccessKeyId"
    );
    assert_eq!(
        walg_failure(&output(127, "sh: wal-g: not found\n")),
        "WAL-G exited with code 127: sh: wal-g: not found"
    );
    assert_eq!(
        walg_failure(&output(124, "WARNING: X is unknown")),
        "it did not answer within 35 seconds"
    );
    assert!(walg_failure(&output(1, &"é".repeat(2000))).chars().count() < 600);
}

#[test]
fn walg_deletion_rejects_unknown_or_mismatched_engine() {
    for (engine, service_type) in [
        ("unknown", "redis"),
        ("redis", "postgres"),
        ("postgres_walg", "redis"),
        ("mariadb_dump", "mariadb"),
    ] {
        assert!(matches!(
            WalgDeletionEngine::resolve(engine, service_type, "backup-fixture"),
            Err(BackupError::Validation(_))
        ));
    }
}

#[test]
fn walg_deletion_requires_exact_identity_and_independent_full_snapshot() {
    let metadata = json!({"walg_identity_version":1, "walg_target_user_data":{"temps_backup_id":"00000000-0000-4000-8000-000000000001"}, "walg_full_backup":true});
    assert_eq!(
        validated_walg_target(&metadata, "00000000-0000-4000-8000-000000000001").unwrap(),
        WalgTargetUserData {
            temps_backup_id: "00000000-0000-4000-8000-000000000001".to_string(),
        }
    );
    assert!(validated_walg_target(&metadata, "00000000-0000-4000-8000-000000000002").is_err());
    for field in [
        "walg_identity_version",
        "walg_target_user_data",
        "walg_full_backup",
    ] {
        let mut incomplete = metadata.clone();
        incomplete.as_object_mut().unwrap().remove(field);
        assert!(
            validated_walg_target(&incomplete, "00000000-0000-4000-8000-000000000001").is_err(),
            "{field}"
        );
    }
    assert!(matches!(
        validated_walg_target(&metadata, "not-a-uuid"),
        Err(BackupError::Validation(_))
    ));
    let mut augmented = metadata.clone();
    augmented["walg_target_user_data"]["unexpected"] = json!(true);
    assert!(validated_walg_target(&augmented, "00000000-0000-4000-8000-000000000001").is_err());
    let mut delta = metadata.clone();
    delta["walg_full_backup"] = json!(false);
    assert!(validated_walg_target(&delta, "00000000-0000-4000-8000-000000000001").is_err());
    assert!(matches!(
        validated_walg_target(&json!({}), "00000000-0000-4000-8000-000000000003"),
        Err(BackupError::Unsupported(_))
    ));
}
