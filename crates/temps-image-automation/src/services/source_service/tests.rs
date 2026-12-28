// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::image_ref::ImageRefError;
use crate::policy::PolicyError;
use crate::test_support::{
    claim, database, digest, follow_tag, reload, resolved, saved_source, shown_version,
    ENVIRONMENT, OTHER_ENVIRONMENT, PROJECT, USER,
};

fn within(actual: chrono::DateTime<chrono::Utc>, expected_seconds_from_now: i64, slack: i64) {
    let delta = (actual - chrono::Utc::now()).num_seconds();
    assert!(
        (delta - expected_seconds_from_now).abs() <= slack,
        "expected about {expected_seconds_from_now}s from now, got {delta}s"
    );
}

#[tokio::test]
async fn an_environment_follows_nothing_until_a_source_is_saved() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());

    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);

    let saved = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag(" nginx ", " stable "),
            None,
            Some(USER),
        )
        .await
        .unwrap();

    assert!(saved.before.is_none());
    let source = saved.after;
    assert_eq!(source.registry_host, "docker.io");
    assert_eq!(source.repository, "library/nginx");
    assert_eq!(source.policy, "tag");
    assert_eq!(source.tag.as_deref(), Some("stable"));
    assert_eq!(source.interval_seconds, 300);
    assert_eq!(source.generation, 0);
    assert!(!source.paused);
    assert_eq!(source.configured_by, Some(USER));
    assert_eq!(source.last_scan_status, None);
    within(source.next_scan_at, 0, 5);
    assert_eq!(
        service.get(PROJECT, ENVIRONMENT).await.unwrap(),
        Some(source)
    );
}

#[tokio::test]
async fn invalid_configuration_is_refused_before_anything_is_stored() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());

    let tagged = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("nginx:1.27", "stable"),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            tagged,
            ImageAutomationError::InvalidImage(ImageRefError::HasTagOrDigest { .. })
        ),
        "{tagged:?}"
    );

    let mut no_tag = follow_tag("nginx", "stable");
    no_tag.tag = None;
    let no_tag = service
        .put(PROJECT, ENVIRONMENT, no_tag, None, None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            no_tag,
            ImageAutomationError::InvalidPolicy(PolicyError::MissingTag)
        ),
        "{no_tag:?}"
    );

    for interval in [0, 59, 86_401, -5] {
        let mut config = follow_tag("nginx", "stable");
        config.interval_seconds = Some(interval);
        let error = service
            .put(PROJECT, ENVIRONMENT, config, None, None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                error,
                ImageAutomationError::InvalidInterval { interval_seconds } if interval_seconds == interval
            ),
            "{interval}: {error:?}"
        );
    }

    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);
}

#[tokio::test]
async fn the_environment_must_belong_to_the_project() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    db.execute_unprepared(
        "INSERT INTO projects(id, name, repo_name, repo_owner, directory, main_branch, preset, \
             slug, created_at, updated_at) \
         VALUES (7102, 'Other', 'repo', 'owner', '/', 'main', 'dockerfile', 'other', now(), now())",
    )
    .await
    .unwrap();
    let service = ImageSourceService::new(db);
    let version = config_version(&saved_source(&service).await);

    // Project 7102 exists, but ENVIRONMENT is project 7101's.
    for error in [
        service.get(7102, ENVIRONMENT).await.unwrap_err(),
        service
            .put(7102, ENVIRONMENT, follow_tag("nginx", "stable"), None, None)
            .await
            .unwrap_err(),
        service
            .delete(7102, ENVIRONMENT, &version)
            .await
            .unwrap_err(),
        service
            .request_sync(7102, ENVIRONMENT, &version, true)
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(
                error,
                ImageAutomationError::EnvironmentNotFound {
                    project_id: 7102,
                    environment_id: ENVIRONMENT
                }
            ),
            "{error:?}"
        );
    }
    let missing_project = service
        .put(
            999_999,
            ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            missing_project,
            ImageAutomationError::ProjectNotFound {
                project_id: 999_999
            }
        ),
        "{missing_project:?}"
    );
    // The other project's attempts changed nothing.
    assert!(service.get(PROJECT, ENVIRONMENT).await.unwrap().is_some());
}

#[tokio::test]
async fn previews_and_projects_hosted_elsewhere_cannot_follow_an_image() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());

    db.execute_unprepared(&format!(
        "UPDATE environments SET is_preview = true WHERE id = {OTHER_ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let preview = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(preview, ImageAutomationError::PreviewEnvironment { .. }),
        "{preview:?}"
    );

    db.execute_unprepared(&format!(
        "UPDATE projects SET hosting = 'external' WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();
    let external = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(external, ImageAutomationError::ProjectNotDeployable { .. }),
        "{external:?}"
    );

    db.execute_unprepared(&format!(
        "UPDATE environments SET deleted_at = now() WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let deleted = service.get(PROJECT, ENVIRONMENT).await.unwrap_err();
    assert!(
        matches!(deleted, ImageAutomationError::EnvironmentNotFound { .. }),
        "{deleted:?}"
    );
}

#[tokio::test]
async fn the_status_says_where_a_source_can_be_saved_and_why_not() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());

    let empty = service.status(PROJECT, ENVIRONMENT).await.unwrap();
    assert_eq!(empty.source, None);
    assert_eq!(empty.unavailable_reason, None);

    let source = saved_source(&service).await;
    let configured = service.status(PROJECT, ENVIRONMENT).await.unwrap();
    assert_eq!(configured.source.map(|found| found.id), Some(source.id));
    assert_eq!(configured.unavailable_reason, None);

    db.execute_unprepared(&format!(
        "UPDATE environments SET is_preview = true WHERE id = {OTHER_ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let preview = service.status(PROJECT, OTHER_ENVIRONMENT).await.unwrap();
    assert_eq!(preview.source, None);
    assert!(
        preview
            .unavailable_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("preview")),
        "{preview:?}"
    );

    // The project changes after its source was saved: the source is still
    // reported, next to the reason its scans now fail.
    db.execute_unprepared(&format!(
        "UPDATE projects SET hosting = 'external' WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();
    let stranded = service.status(PROJECT, ENVIRONMENT).await.unwrap();
    assert_eq!(stranded.source.map(|found| found.id), Some(source.id));
    let reason = stranded.unavailable_reason.expect("a reason");
    let refusal = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert_eq!(
        reason,
        refusal.to_string(),
        "the status gives the reason a save would be refused with"
    );

    let missing = service.status(PROJECT, 999_999).await.unwrap_err();
    assert!(
        matches!(missing, ImageAutomationError::EnvironmentNotFound { .. }),
        "{missing:?}"
    );
}

#[tokio::test]
async fn changing_only_the_schedule_keeps_the_scan_state_and_retargeting_forgets_it() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let attempt = service
        .mark_attempted(&source, &resolved("latest", &digest('a')))
        .await
        .unwrap();
    assert!(attempt.is_some());

    let mut slower = follow_tag("ghcr.io/org/app", "latest");
    slower.interval_seconds = Some(900);
    slower.paused = Some(true);
    let saved = service
        .put(PROJECT, ENVIRONMENT, slower, None, Some(USER))
        .await
        .unwrap();
    assert_eq!(
        saved.before.as_ref().map(|before| before.interval_seconds),
        Some(300)
    );
    assert_eq!(saved.after.interval_seconds, 900);
    assert!(saved.after.paused);
    assert_eq!(saved.after.generation, source.generation + 1);
    assert_eq!(
        saved.after.last_attempted_digest,
        Some(digest('a')),
        "pausing must not forget what was deployed"
    );
    assert_eq!(
        saved.after.last_attempt_seq, attempt,
        "nor which attempt its deployment request belongs to"
    );

    let retargeted = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "stable"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    assert_eq!(retargeted.generation, source.generation + 2);
    assert_eq!(retargeted.last_attempted_digest, None);
    assert_eq!(
        retargeted.last_attempt_seq, None,
        "a request still on its way for the old target finds no attempt"
    );
    assert_eq!(retargeted.last_seen_digest, None);
    assert_eq!(retargeted.last_scan_status, None);
    assert!(!retargeted.paused);
    within(retargeted.next_scan_at, 0, 5);
    assert_eq!(retargeted.id, source.id, "one row per environment");
}

#[tokio::test]
async fn a_shorter_interval_applies_to_the_scan_already_scheduled() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());
    let mut daily = follow_tag("ghcr.io/org/app", "latest");
    daily.interval_seconds = Some(86_400);
    service
        .put(PROJECT, ENVIRONMENT, daily, None, Some(USER))
        .await
        .unwrap();
    // The claim schedules the next scan about a day ahead.
    let claimed = service.claim_due(8).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert!((claimed[0].next_scan_at - chrono::Utc::now()).num_seconds() > 70_000);

    let mut every_minute = follow_tag("ghcr.io/org/app", "latest");
    every_minute.interval_seconds = Some(60);
    let faster = service
        .put(PROJECT, ENVIRONMENT, every_minute, None, Some(USER))
        .await
        .unwrap()
        .after;
    assert_eq!(faster.interval_seconds, 60);
    within(faster.next_scan_at, 60, 5);

    // A longer interval moves nothing: the next claim applies it.
    let mut hourly = follow_tag("ghcr.io/org/app", "latest");
    hourly.interval_seconds = Some(3600);
    let slower = service
        .put(PROJECT, ENVIRONMENT, hourly, None, Some(USER))
        .await
        .unwrap()
        .after;
    assert_eq!(slower.interval_seconds, 3600);
    assert_eq!(slower.next_scan_at, faster.next_scan_at);

    // Nor does it bring forward a scan that is further out than the new
    // interval, as one waiting out a failure backoff is.
    test.connection_arc()
        .execute_unprepared(
            "UPDATE environment_image_sources SET next_scan_at = now() + interval '6 hours'",
        )
        .await
        .unwrap();
    let mut two_hourly = follow_tag("ghcr.io/org/app", "latest");
    two_hourly.interval_seconds = Some(7200);
    let slowest = service
        .put(PROJECT, ENVIRONMENT, two_hourly, None, Some(USER))
        .await
        .unwrap()
        .after;
    within(slowest.next_scan_at, 21_600, 10);
}

#[tokio::test]
async fn a_changed_interval_does_not_cut_short_a_registrys_wait() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let with_interval = |seconds: i32| {
        let mut config = follow_tag("ghcr.io/org/app", "latest");
        config.interval_seconds = Some(seconds);
        config
    };
    let save = |seconds: i32| {
        let service = &service;
        async move {
            service
                .put(
                    PROJECT,
                    ENVIRONMENT,
                    with_interval(seconds),
                    None,
                    Some(USER),
                )
                .await
                .unwrap()
                .after
        }
    };
    save(86_400).await;
    let claimed = service.claim_due(8).await.unwrap();
    assert_eq!(claimed.len(), 1);

    // The registry answers 429 and asks for an hour.
    assert!(service
        .defer_registry(&claimed[0], Duration::from_secs(3600))
        .await
        .unwrap());

    // A shorter interval comes forward only as far as the wait allows.
    let shorter = save(60).await;
    within(shorter.next_scan_at, 3600, 10);
    within(shorter.registry_wait_until.expect("remembered"), 3600, 10);

    // A longer one moves nothing, in either direction.
    let longer = save(900).await;
    assert_eq!(longer.next_scan_at, shorter.next_scan_at);

    // Once the wait is over, a shorter interval applies in full.
    db.execute_unprepared(
        "UPDATE environment_image_sources SET registry_wait_until = now() - interval '1 second'",
    )
    .await
    .unwrap();
    let after_the_wait = save(300).await;
    within(after_the_wait.next_scan_at, 300, 10);

    // The wait belonged to that registry: another one starts without it.
    let mut elsewhere = follow_tag("registry.example.com/org/app", "latest");
    elsewhere.interval_seconds = Some(300);
    let moved = service
        .put(PROJECT, ENVIRONMENT, elsewhere, None, Some(USER))
        .await
        .unwrap()
        .after;
    assert_eq!(moved.registry_wait_until, None);
}

#[tokio::test]
async fn deleting_one_environments_source_leaves_its_neighbour() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());
    let source = saved_source(&service).await;
    let neighbour = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    let removed = service
        .delete(PROJECT, ENVIRONMENT, &config_version(&source))
        .await
        .unwrap();

    assert_eq!(removed.id, source.id);
    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);
    assert_eq!(
        service.get(PROJECT, OTHER_ENVIRONMENT).await.unwrap(),
        Some(neighbour)
    );
    let again = service
        .delete(PROJECT, ENVIRONMENT, &config_version(&source))
        .await
        .unwrap_err();
    assert!(
        matches!(
            again,
            ImageAutomationError::SourceNotFound {
                project_id: PROJECT,
                environment_id: ENVIRONMENT
            }
        ),
        "{again:?}"
    );
}

#[tokio::test]
async fn a_sync_makes_the_source_due_and_redeploy_forgets_the_attempt() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let version = config_version(&source);
    let claimed = service.claim_due(8).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert!(service
        .mark_attempted(&claimed[0], &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .is_some());
    assert!(service.claim_due(8).await.unwrap().is_empty());

    let synced = service
        .request_sync(PROJECT, ENVIRONMENT, &version, false)
        .await
        .unwrap();
    assert_eq!(synced.last_attempted_digest, Some(digest('a')));
    assert_eq!(
        config_version(&synced),
        version,
        "asking for a scan changes nothing a client was shown"
    );
    assert!(
        synced.claim_seq > claimed[0].claim_seq,
        "a scan that was already running stores nothing from here on"
    );
    assert!(!service.record_seen(&claimed[0], None).await.unwrap());
    assert_eq!(service.claim_due(8).await.unwrap().len(), 1);

    let redeploy = service
        .request_sync(PROJECT, ENVIRONMENT, &version, true)
        .await
        .unwrap();
    assert_eq!(redeploy.last_attempted_digest, None);
    assert_eq!(redeploy.last_attempted_tag, None);
    assert_eq!(redeploy.last_attempt_seq, None);
    assert_eq!(
        redeploy.last_seen_digest,
        Some(digest('a')),
        "what was seen is history, not a decision"
    );

    let mut paused = follow_tag("ghcr.io/org/app", "latest");
    paused.paused = Some(true);
    service
        .put(PROJECT, ENVIRONMENT, paused, None, Some(USER))
        .await
        .unwrap();
    let refused = service
        .request_sync(PROJECT, ENVIRONMENT, &shown_version(&service).await, false)
        .await
        .unwrap_err();
    assert!(
        matches!(refused, ImageAutomationError::SourcePaused { .. }),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_due_source_is_claimed_once_and_moved_one_interval_ahead() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;

    let claimed = service.claim_due(8).await.unwrap();

    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, source.id);
    // 300s ±10%.
    within(claimed[0].next_scan_at, 300, 35);
    assert!(
        service.claim_due(8).await.unwrap().is_empty(),
        "a claimed source is not due again until its interval has passed"
    );
}

#[tokio::test]
async fn paused_removed_and_not_yet_due_sources_are_never_claimed() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let staging = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    // Paused.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET paused = true WHERE id = {}",
        source.id
    ))
    .await
    .unwrap();
    // Not due yet.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET next_scan_at = now() + interval '1 hour' \
         WHERE id = {}",
        staging.id
    ))
    .await
    .unwrap();
    assert!(service.claim_due(8).await.unwrap().is_empty());

    // Due again, but its environment was removed.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET paused = false, next_scan_at = now(); \
         UPDATE environments SET deleted_at = now() WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let claimed = service.claim_due(8).await.unwrap();
    assert_eq!(
        claimed.iter().map(|row| row.id).collect::<Vec<_>>(),
        vec![staging.id]
    );

    // And a removed project takes all of its sources with it.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET next_scan_at = now(); \
         UPDATE projects SET is_deleted = true WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();
    assert!(service.claim_due(8).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_claim_limit_is_respected() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());
    saved_source(&service).await;
    service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap();

    assert_eq!(service.claim_due(1).await.unwrap().len(), 1);
    assert_eq!(service.claim_due(1).await.unwrap().len(), 1);
    assert!(service.claim_due(1).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_digest_is_marked_attempted_exactly_once() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let image = resolved("latest", &digest('a'));

    let source = claim(&service, &db, source.id).await;
    let attempt = service
        .mark_attempted(&source, &image)
        .await
        .unwrap()
        .expect("a digest not attempted yet");
    assert_eq!(
        attempt, source.claim_seq,
        "the attempt is named by its claim"
    );
    assert!(
        service
            .mark_attempted(&source, &image)
            .await
            .unwrap()
            .is_none(),
        "the second scan that resolved the same digest must not deploy"
    );

    let stored = reload(&db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert_eq!(stored.last_attempted_tag.as_deref(), Some("latest"));
    assert_eq!(stored.last_seen_digest, Some(digest('a')));
    assert_eq!(stored.last_attempt_seq, Some(attempt));
    assert_eq!(stored.last_attempt_settled_at, None);
    assert!(stored.last_attempted_at.is_some());
    assert_eq!(
        stored.last_scan_status, None,
        "the scan has not succeeded until the deployment is asked for"
    );
    service
        .record_requested(&source, attempt, false)
        .await
        .unwrap();
    let requested = reload(&db, source.id).await;
    assert_eq!(requested.last_scan_status.as_deref(), Some("ok"));
    assert_eq!(requested.last_attempt_settled_at, None);

    // A different digest is a new attempt, with a number of its own.
    let next = claim(&service, &db, source.id).await;
    let second = service
        .mark_attempted(&next, &resolved("latest", &digest('b')))
        .await
        .unwrap()
        .expect("another digest");
    assert_ne!(second, attempt);
    service.record_requested(&next, second, true).await.unwrap();
    assert!(reload(&db, source.id)
        .await
        .last_attempt_settled_at
        .is_some());
}

#[tokio::test]
async fn a_scan_that_read_an_older_configuration_stores_nothing() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let stale = saved_source(&service).await;
    // The source is repointed while the scan that read `stale` is running.
    let current = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/other", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    let image = resolved("latest", &digest('a'));

    assert!(service
        .mark_attempted(&stale, &image)
        .await
        .unwrap()
        .is_none());
    assert!(!service.record_seen(&stale, Some(&image)).await.unwrap());
    assert_eq!(
        service
            .record_failure(&stale, "boom", Duration::from_secs(600))
            .await
            .unwrap(),
        None
    );
    assert!(!service
        .defer_registry(&stale, Duration::from_secs(600))
        .await
        .unwrap());

    assert_eq!(reload(&db, stale.id).await, current);
}

#[tokio::test]
async fn a_released_attempt_restores_what_was_attempted_before() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let first_claim = claim(&service, &db, source.id).await;
    let first = service
        .mark_attempted(&first_claim, &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .expect("a digest not attempted yet");
    service
        .record_requested(&first_claim, first, true)
        .await
        .unwrap();
    let before = claim(&service, &db, source.id).await;
    let next = resolved("latest", &digest('b'));
    let attempt = service
        .mark_attempted(&before, &next)
        .await
        .unwrap()
        .expect("a digest not attempted yet");

    service.release_attempt(&before, attempt).await.unwrap();

    let after = reload(&db, source.id).await;
    assert_eq!(after.last_attempted_digest, Some(digest('a')));
    assert_eq!(after.last_attempt_seq, Some(first));
    assert_eq!(
        after.last_attempt_settled_at, before.last_attempt_settled_at,
        "the earlier attempt is as settled as it was"
    );
    assert!(
        service
            .mark_attempted(&claim(&service, &db, source.id).await, &next)
            .await
            .unwrap()
            .is_some(),
        "the released digest can be attempted again"
    );
}

#[tokio::test]
async fn a_failure_is_counted_bounded_and_scheduled() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let long_and_dirty = format!("line one\nline two\u{7}{}", "x".repeat(2000));

    service
        .record_failure(&source, &long_and_dirty, Duration::from_secs(1200))
        .await
        .unwrap();
    assert_eq!(
        service
            .record_failure(&source, "again", Duration::from_secs(1200))
            .await
            .unwrap(),
        Some(2)
    );

    let stored = reload(&db, source.id).await;
    assert_eq!(stored.consecutive_failures, 2);
    assert_eq!(stored.last_scan_status.as_deref(), Some("failed"));
    assert_eq!(stored.last_scan_error.as_deref(), Some("again"));
    within(stored.next_scan_at, 1200, 10);

    service
        .record_failure(&stored, &long_and_dirty, Duration::from_secs(60))
        .await
        .unwrap();
    let message = reload(&db, source.id).await.last_scan_error.unwrap();
    assert_eq!(message.chars().count(), 500);
    assert!(!message.contains('\n') && !message.contains('\u{7}'));

    // A successful scan clears it.
    service
        .record_seen(&stored, Some(&resolved("latest", &digest('a'))))
        .await
        .unwrap();
    let recovered = reload(&db, source.id).await;
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(recovered.last_scan_error, None);
    assert_eq!(recovered.last_scan_status.as_deref(), Some("ok"));
    assert_eq!(recovered.last_attempted_digest, None);
}

#[tokio::test]
async fn a_rate_limited_registry_defers_only_its_own_sources_and_never_brings_one_forward() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let ghcr = saved_source(&service).await;
    let hub = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    assert!(service
        .defer_registry(&ghcr, Duration::from_secs(600))
        .await
        .unwrap());

    let deferred = reload(&db, ghcr.id).await;
    within(deferred.next_scan_at, 600, 10);
    within(deferred.registry_wait_until.expect("remembered"), 600, 10);
    let untouched = reload(&db, hub.id).await;
    assert_eq!(untouched.next_scan_at, hub.next_scan_at);
    assert_eq!(untouched.registry_wait_until, None);

    // Already further out than the deferral: untouched.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET next_scan_at = now() + interval '2 hours' \
         WHERE id = {}",
        ghcr.id
    ))
    .await
    .unwrap();
    service
        .defer_registry(&ghcr, Duration::from_secs(600))
        .await
        .unwrap();
    let later = reload(&db, ghcr.id).await;
    within(later.next_scan_at, 7200, 10);
    within(later.registry_wait_until.expect("remembered"), 600, 10);
}

/// The wait a registry asked for holds whatever schedules the next scan
/// afterwards: a failure's own backoff, a scan somebody asks for, and
/// resuming a source that was paused when the registry said so.
#[tokio::test]
async fn a_registrys_wait_holds_on_every_path_that_schedules_a_scan() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let failing = saved_source(&service).await;
    let mut paused_config = follow_tag("ghcr.io/org/api", "latest");
    paused_config.paused = Some(true);
    let paused = service
        .put(PROJECT, OTHER_ENVIRONMENT, paused_config, None, Some(USER))
        .await
        .unwrap()
        .after;

    service
        .defer_registry(&failing, Duration::from_secs(900))
        .await
        .unwrap();
    within(
        reload(&db, paused.id)
            .await
            .registry_wait_until
            .expect("a paused source remembers the wait too"),
        900,
        10,
    );

    // A scan that was already running fails with its ordinary backoff.
    service
        .record_failure(&failing, "timed out", Duration::from_secs(300))
        .await
        .unwrap();
    within(reload(&db, failing.id).await.next_scan_at, 900, 10);

    // Somebody asks for a scan now.
    let synced = service
        .request_sync(PROJECT, ENVIRONMENT, &config_version(&failing), false)
        .await
        .unwrap();
    within(synced.next_scan_at, 900, 10);

    // The paused source is resumed.
    let resumed = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    within(resumed.next_scan_at, 900, 10);
    assert!(service.claim_due(10).await.unwrap().is_empty());

    // Even a row written as due is not claimed while the wait lasts.
    db.execute_unprepared(
        "UPDATE environment_image_sources SET next_scan_at = now() - interval '1 second'",
    )
    .await
    .unwrap();
    assert!(service.claim_due(10).await.unwrap().is_empty());

    // Once the wait is over for one of them, that one is claimed and its
    // neighbour is still held.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources \
         SET registry_wait_until = now() - interval '1 second' WHERE id = {}",
        failing.id
    ))
    .await
    .unwrap();
    let claimed: Vec<i32> = service
        .claim_due(10)
        .await
        .unwrap()
        .into_iter()
        .map(|source| source.id)
        .collect();
    assert_eq!(claimed, vec![failing.id]);
}

/// A source that moves to another registry is not held by the wait of the
/// one it left, on the paths that honour a wait.
#[tokio::test]
async fn a_source_that_moved_registry_is_not_held_by_the_old_wait() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    service
        .defer_registry(&source, Duration::from_secs(900))
        .await
        .unwrap();

    let moved = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    assert_eq!(moved.registry_wait_until, None);
    within(moved.next_scan_at, 0, 5);
    let claimed = service.claim_due(10).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].id, source.id);
}

/// A scan that outlasts its claim is claimed again, by this process or by
/// another control plane. From then on the older scan holds an answer the
/// newer one may already have replaced: it stores nothing at all, whatever
/// it found and in whatever order the two finish.
#[tokio::test]
async fn only_the_latest_claim_of_a_source_stores_anything() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let older = claim(&service, &db, source.id).await;
    let newer = claim(&service, &db, source.id).await;
    assert!(newer.claim_seq > older.claim_seq);
    assert_eq!(newer.generation, older.generation);

    // The newer scan finds that no tag qualifies any more.
    assert!(service.record_seen(&newer, None).await.unwrap());
    let settled = reload(&db, source.id).await;

    // The older one still holds the digest that was withdrawn.
    let withdrawn = resolved("latest", &digest('b'));
    assert_eq!(
        service.mark_attempted(&older, &withdrawn).await.unwrap(),
        None,
        "the withdrawn digest is not attempted"
    );
    assert!(!service.record_seen(&older, Some(&withdrawn)).await.unwrap());
    assert_eq!(
        service
            .record_failure(&older, "timed out", Duration::from_secs(3600))
            .await
            .unwrap(),
        None
    );
    assert!(!service
        .defer_registry(&older, Duration::from_secs(3600))
        .await
        .unwrap());
    service
        .wait_out_registry(&older, Duration::from_secs(3600))
        .await
        .unwrap();
    assert!(!service.claim_resend(&older, Duration::ZERO).await.unwrap());
    assert_eq!(
        reload(&db, source.id).await,
        settled,
        "nothing the older scan did reached the row"
    );
    assert_eq!(settled.last_scan_status.as_deref(), Some("no_match"));

    // The newer one still does.
    assert!(service
        .mark_attempted(&newer, &resolved("latest", &digest('c')))
        .await
        .unwrap()
        .is_some());
}

/// Saving another interval while a deployment is being queued changes the
/// generation and keeps the attempt. If the queue then refuses the job, the
/// attempt is still released; an attempt that is no longer this one is not.
#[tokio::test]
async fn an_attempt_is_released_across_a_schedule_only_save_and_no_other_attempt_is() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let first = resolved("latest", &digest('a'));
    let first_at = service
        .mark_attempted(&source, &first)
        .await
        .unwrap()
        .expect("a digest not attempted yet");

    let mut slower = follow_tag("ghcr.io/org/app", "latest");
    slower.interval_seconds = Some(1800);
    let saved = service
        .put(PROJECT, ENVIRONMENT, slower, None, Some(USER))
        .await
        .unwrap()
        .after;
    assert_ne!(saved.generation, source.generation);
    assert_eq!(saved.last_attempted_digest, Some(digest('a')));

    service.release_attempt(&source, first_at).await.unwrap();
    let released = reload(&db, source.id).await;
    assert_eq!(
        released.last_attempted_digest, None,
        "the digest nobody queued is tried again by the next scan"
    );
    assert_eq!(released.interval_seconds, 1800);

    // A later attempt of another digest is not this one's to release.
    let second = resolved("latest", &digest('b'));
    assert!(service
        .mark_attempted(&claim(&service, &db, source.id).await, &second)
        .await
        .unwrap()
        .is_some());
    service.release_attempt(&source, first_at).await.unwrap();
    assert_eq!(
        reload(&db, source.id).await.last_attempted_digest,
        Some(digest('b'))
    );
}

/// The deployment of an attempt could not be queued, and before that was
/// known somebody asked for a redeploy and the next scan attempted the same
/// digest again and queued it. Releasing the first attempt then must not
/// undo the second: its deployment exists, and a released digest would be
/// deployed once more by the scan after.
#[tokio::test]
async fn a_later_attempt_of_the_same_digest_is_not_released_by_an_earlier_one() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let image = resolved("latest", &digest('a'));
    let first_at = service
        .mark_attempted(&source, &image)
        .await
        .unwrap()
        .expect("a digest not attempted yet");

    let again = service
        .request_sync(PROJECT, ENVIRONMENT, &config_version(&source), true)
        .await
        .unwrap();
    assert_eq!(again.last_attempted_digest, None);
    let second_at = service
        .mark_attempted(&again, &image)
        .await
        .unwrap()
        .expect("a redeploy attempts the digest again");
    assert_ne!(first_at, second_at);

    service.release_attempt(&source, first_at).await.unwrap();
    let stored = reload(&db, source.id).await;
    assert_eq!(
        stored.last_attempted_digest,
        Some(digest('a')),
        "the second attempt was queued and stays recorded"
    );
    assert_eq!(stored.last_attempt_seq, Some(second_at));

    // The attempt's own scan can still release it.
    service.release_attempt(&again, second_at).await.unwrap();
    assert_eq!(reload(&db, source.id).await.last_attempted_digest, None);
}

#[tokio::test]
async fn a_new_deployment_inherits_the_runtime_of_the_one_it_replaces() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;

    assert_eq!(
        service.deployment_target(&source).await.unwrap(),
        DeploymentTarget::default(),
        "nothing is deployed yet"
    );

    db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', \
             '{{\"healthCheckPath\": \"/healthz\", \"command\": [\"serve\", \"--port\", \"8080\"]}}'::jsonb, \
             'ghcr.io/org/app:latest', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();

    assert_eq!(
        service.deployment_target(&source).await.unwrap(),
        DeploymentTarget {
            current_image: Some("ghcr.io/org/app:latest".to_string()),
            health_check_path: Some("/healthz".to_string()),
            command: Some(vec![
                "serve".to_string(),
                "--port".to_string(),
                "8080".to_string()
            ]),
        }
    );
}

/// The claim compares `next_scan_at` with the database's `now()`. A source
/// made due with this process's clock would not be due when that clock runs
/// ahead of the database's.
#[tokio::test]
async fn due_now_means_due_by_the_databases_clock() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let due = |id: i32| {
        let db = db.clone();
        async move {
            db.query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                format!(
                    "SELECT next_scan_at <= now() AS due FROM environment_image_sources \
                     WHERE id = {id}"
                ),
            ))
            .await
            .unwrap()
            .unwrap()
            .try_get::<bool>("", "due")
            .unwrap()
        }
    };

    let source = saved_source(&service).await;
    assert!(due(source.id).await, "a new source is due immediately");

    service.claim_due(8).await.unwrap();
    assert!(!due(source.id).await);
    service
        .request_sync(PROJECT, ENVIRONMENT, &config_version(&source), false)
        .await
        .unwrap();
    assert!(due(source.id).await, "a sync makes it due immediately");

    service.claim_due(8).await.unwrap();
    service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "stable"),
            None,
            Some(USER),
        )
        .await
        .unwrap();
    assert!(due(source.id).await, "retargeting makes it due immediately");
}

/// A source added to a registry that asked its other sources to wait takes
/// that wait: its first scan is not sent into the cooldown, and it is due
/// when the cooldown ends.
#[tokio::test]
async fn a_source_added_while_its_registry_asked_to_wait_waits_with_the_rest() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let limited = saved_source(&service).await;
    service
        .defer_registry(&limited, Duration::from_secs(900))
        .await
        .unwrap();

    let added = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    within(
        added.registry_wait_until.expect("the registry's wait"),
        900,
        10,
    );
    within(added.next_scan_at, 900, 10);
    assert!(service.claim_due(10).await.unwrap().is_empty());

    // So does one that moves there from another registry.
    service
        .delete(PROJECT, OTHER_ENVIRONMENT, &config_version(&added))
        .await
        .unwrap();
    let elsewhere = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("nginx", "stable"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    assert_eq!(elsewhere.registry_wait_until, None);
    let moved = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    within(
        moved.registry_wait_until.expect("the registry's wait"),
        900,
        10,
    );
    within(moved.next_scan_at, 900, 10);
}

fn changed(error: &ImageAutomationError) -> bool {
    matches!(
        error,
        ImageAutomationError::SourceChanged {
            project_id: PROJECT,
            environment_id: ENVIRONMENT
        }
    )
}

/// A change, a removal and a scan request apply to the configuration the
/// caller was shown. If the source is another one by then, nothing is
/// written, not even partly.
#[tokio::test]
async fn a_write_made_for_a_configuration_that_changed_writes_nothing() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let shown = saved_source(&service).await;
    let shown_version = config_version(&shown);

    // Somebody else points the environment at another image meanwhile.
    let current = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/other", "stable"),
            Some(&shown_version),
            Some(USER),
        )
        .await
        .expect("the version that was shown is the current one")
        .after;
    assert_ne!(config_version(&current), shown_version);

    let mut pause = follow_tag("ghcr.io/org/app", "latest");
    pause.paused = Some(true);
    let stale_put = service
        .put(PROJECT, ENVIRONMENT, pause, Some(&shown_version), None)
        .await
        .unwrap_err();
    assert!(changed(&stale_put), "{stale_put:?}");
    let stale_sync = service
        .request_sync(PROJECT, ENVIRONMENT, &shown_version, true)
        .await
        .unwrap_err();
    assert!(changed(&stale_sync), "{stale_sync:?}");
    let stale_delete = service
        .delete(PROJECT, ENVIRONMENT, &shown_version)
        .await
        .unwrap_err();
    assert!(changed(&stale_delete), "{stale_delete:?}");
    for nonsense in ["", "latest", "0", "1.x", &format!("{}.", current.id)] {
        let error = service
            .delete(PROJECT, ENVIRONMENT, nonsense)
            .await
            .unwrap_err();
        assert!(changed(&error), "{nonsense:?}: {error:?}");
    }
    assert_eq!(
        reload(&db, current.id).await,
        current,
        "the pause, the redeploy and the removal were for another image"
    );

    // Removing the source and saving one again is another source, even with
    // the same image and the same number of changes.
    service
        .delete(PROJECT, ENVIRONMENT, &config_version(&current))
        .await
        .expect("the current version removes it");
    let gone = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(&shown_version),
            None,
        )
        .await
        .unwrap_err();
    assert!(changed(&gone), "a version cannot create a source: {gone:?}");
    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);
    let recreated = saved_source(&service).await;
    assert_eq!(recreated.generation, shown.generation);
    assert_ne!(config_version(&recreated), shown_version);
    let stale_delete = service
        .delete(PROJECT, ENVIRONMENT, &shown_version)
        .await
        .unwrap_err();
    assert!(changed(&stale_delete), "{stale_delete:?}");
    assert_eq!(reload(&db, recreated.id).await, recreated);
}

/// Two people open the section of an environment that follows nothing, and
/// both fill the form. The first save creates the source. The second was
/// made for an environment without one: it is refused, and the first is
/// still there, instead of being replaced by a form that never showed it.
#[tokio::test]
async fn a_first_save_made_for_an_environment_that_follows_nothing_does_not_replace_another() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());

    let first = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(NO_SOURCE_VERSION),
            Some(USER),
        )
        .await
        .expect("nothing was followed yet");
    assert_eq!(first.before, None);

    let second = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "stable"),
            Some(NO_SOURCE_VERSION),
            Some(USER),
        )
        .await
        .unwrap_err();
    assert!(changed(&second), "{second:?}");
    assert_eq!(
        service.get(PROJECT, ENVIRONMENT).await.unwrap(),
        Some(first.after.clone())
    );

    // Once it is removed there is nothing again, and a first save applies.
    service
        .delete(PROJECT, ENVIRONMENT, &config_version(&first.after))
        .await
        .unwrap();
    // The removed source's own version names nothing that exists.
    let stale = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(&config_version(&first.after)),
            Some(USER),
        )
        .await
        .unwrap_err();
    assert!(changed(&stale), "{stale:?}");
    service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "stable"),
            Some(NO_SOURCE_VERSION),
            Some(USER),
        )
        .await
        .expect("nothing is followed again");
}

/// The same two first saves at the same moment: one creates the source.
#[tokio::test]
async fn of_two_first_saves_at_once_one_applies() {
    let Some(test) = database().await else { return };
    let service = ImageSourceService::new(test.connection_arc());

    for round in 0..6 {
        let (first, second) = tokio::join!(
            service.put(
                PROJECT,
                ENVIRONMENT,
                follow_tag("ghcr.io/org/app", "latest"),
                Some(NO_SOURCE_VERSION),
                Some(USER),
            ),
            service.put(
                PROJECT,
                ENVIRONMENT,
                follow_tag("ghcr.io/org/api", "stable"),
                Some(NO_SOURCE_VERSION),
                Some(USER),
            ),
        );
        let (saved, refused) = match (first, second) {
            (Ok(saved), Err(refused)) | (Err(refused), Ok(saved)) => (saved, refused),
            other => panic!("round {round}: exactly one applies, got {other:?}"),
        };
        // Refused under the lock when it came second, or by the unique
        // index when both found nothing; either is the same 409 to a client.
        assert!(
            changed(&refused) || matches!(refused, ImageAutomationError::ConcurrentWrite { .. }),
            "round {round}: {refused:?}"
        );
        assert_eq!(
            service.get(PROJECT, ENVIRONMENT).await.unwrap(),
            Some(saved.after.clone()),
            "round {round}"
        );
        service
            .delete(PROJECT, ENVIRONMENT, &config_version(&saved.after))
            .await
            .unwrap();
    }
}

/// What an environment runs and whether something else is on its way there
/// are read as of one moment. A deployment keeps taking over from the current
/// one and handing back; every read is one of the two states that existed,
/// never the image of one with the "nothing on its way" of the other, which
/// is what would record the registry's image as running while it is not.
#[tokio::test]
async fn what_runs_and_what_is_on_its_way_are_read_as_of_one_moment() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let (old, new) = (
        format!("ghcr.io/org/app@{}", digest('a')),
        format!("ghcr.io/org/app@{}", digest('b')),
    );
    db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', '{{}}'::jsonb, \
                 '{old}', now(), now()), \
                (7302, {PROJECT}, {ENVIRONMENT}, 'shop-2', 'running', '{{}}'::jsonb, \
                 '{new}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switching = tokio::spawn({
        let (db, stop) = (db.clone(), stop.clone());
        async move {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                // Each is one statement batch, so one transaction: 7302
                // finishes and becomes the current one, then it all starts
                // over.
                for (state, current) in [("completed", 7302), ("running", 7301)] {
                    db.execute_unprepared(&format!(
                        "UPDATE deployments SET state = '{state}' WHERE id = 7302; \
                         UPDATE environments SET current_deployment_id = {current} \
                         WHERE id = {ENVIRONMENT}"
                    ))
                    .await
                    .unwrap();
                }
            }
        }
    });

    for read in 0..600 {
        let state = service.rollout_state(&source).await.unwrap();
        let seen = (state.current_image.as_deref(), state.outstanding);
        assert!(
            seen == (Some(old.as_str()), true) || seen == (Some(new.as_str()), false),
            "read {read} saw a state that never existed: {seen:?}"
        );
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    switching.await.unwrap();
}

/// Two people act on the same page at once. Each write locks the row and
/// compares the version under the lock, so exactly one of them applies.
#[tokio::test]
async fn of_two_writes_made_for_the_same_version_one_applies() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());

    for round in 0..8 {
        let shown = match service.get(PROJECT, ENVIRONMENT).await.unwrap() {
            Some(source) => source,
            None => saved_source(&service).await,
        };
        let version = config_version(&shown);
        let mut slower = follow_tag("ghcr.io/org/app", "latest");
        slower.interval_seconds = Some(600 + round);
        let mut paused = follow_tag("ghcr.io/org/app", "latest");
        paused.paused = Some(true);

        let (first, second, removal) = tokio::join!(
            service.put(PROJECT, ENVIRONMENT, slower, Some(&version), Some(USER)),
            service.put(PROJECT, ENVIRONMENT, paused, Some(&version), Some(USER)),
            service.delete(PROJECT, ENVIRONMENT, &version),
        );

        let applied = [first.is_ok(), second.is_ok(), removal.is_ok()];
        assert_eq!(
            applied.iter().filter(|applied| **applied).count(),
            1,
            "round {round}: {applied:?}"
        );
        for error in [
            first.as_ref().err(),
            second.as_ref().err(),
            removal.as_ref().err(),
        ]
        .into_iter()
        .flatten()
        {
            assert!(
                changed(error) || matches!(error, ImageAutomationError::SourceNotFound { .. }),
                "round {round}: {error:?}"
            );
        }
        let stored = service.get(PROJECT, ENVIRONMENT).await.unwrap();
        match (first, second) {
            (Ok(saved), _) | (_, Ok(saved)) => {
                assert_eq!(saved.before.as_ref(), Some(&shown), "round {round}");
                assert_eq!(stored, Some(saved.after), "round {round}");
            }
            _ => assert_eq!(stored, None, "round {round}"),
        }
    }
}

/// Deleting an environment removes its image source in the transaction that
/// marks it deleted, holding the environment's row. A save that arrives at
/// the same moment waits for that transaction and is then refused: the
/// deleted environment's row is reused when one with its name is created
/// again, and a source left on it would start deploying there.
#[tokio::test]
async fn a_save_that_races_the_environments_deletion_leaves_no_source_behind() {
    use sea_orm::TransactionTrait;

    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = Arc::new(ImageSourceService::new(db.clone()));

    // The deletion, up to the point where it holds the environment's row.
    let deletion = db.begin().await.unwrap();
    deletion
        .execute_unprepared(&format!(
            "SELECT id FROM environments WHERE id = {ENVIRONMENT} FOR UPDATE"
        ))
        .await
        .unwrap();
    deletion
        .execute_unprepared(&format!(
            "DELETE FROM environment_image_sources WHERE environment_id = {ENVIRONMENT}"
        ))
        .await
        .unwrap();

    let save = tokio::spawn({
        let service = service.clone();
        async move {
            service
                .put(
                    PROJECT,
                    ENVIRONMENT,
                    follow_tag("ghcr.io/org/app", "latest"),
                    None,
                    Some(USER),
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !save.is_finished(),
        "the save did not wait for the deletion that holds the environment"
    );

    deletion
        .execute_unprepared(&format!(
            "UPDATE environments SET deleted_at = now() WHERE id = {ENVIRONMENT}"
        ))
        .await
        .unwrap();
    deletion.commit().await.unwrap();

    let refused = save.await.expect("save task").unwrap_err();
    assert!(
        matches!(
            refused,
            ImageAutomationError::EnvironmentNotFound {
                project_id: PROJECT,
                environment_id: ENVIRONMENT
            }
        ),
        "{refused:?}"
    );
    let left = db
        .query_one(Statement::from_string(
            DatabaseBackend::Postgres,
            format!(
                "SELECT count(*) AS sources FROM environment_image_sources \
                 WHERE environment_id = {ENVIRONMENT}"
            ),
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get::<i64>("", "sources")
        .unwrap();
    assert_eq!(left, 0, "a source was saved on a deleted environment");
}

/// A save that fails half-way leaves what was there. Here the unique index
/// refuses the second step of a retarget (the row is rewritten, then made
/// due): none of the first step survives.
#[tokio::test]
async fn a_save_that_fails_part_way_changes_nothing() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    assert!(service
        .mark_attempted(&source, &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .is_some());
    let before = reload(&db, source.id).await;
    // The statement that makes a retargeted source due fails.
    db.execute_unprepared(
        "CREATE FUNCTION refuse_due() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
             IF NEW.last_attempted_digest IS NULL AND OLD.last_attempted_digest IS NULL \
                AND NEW.repository = 'org/other' THEN \
                 RAISE EXCEPTION 'storage is failing'; \
             END IF; \
             RETURN NEW; \
         END $$; \
         CREATE TRIGGER refuse_due BEFORE UPDATE ON environment_image_sources \
             FOR EACH ROW EXECUTE FUNCTION refuse_due();",
    )
    .await
    .unwrap();

    let error = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/other", "latest"),
            Some(&config_version(&before)),
            Some(USER),
        )
        .await
        .unwrap_err();

    assert!(
        matches!(
            error,
            ImageAutomationError::Database {
                operation: "make the image source due",
                ..
            }
        ),
        "{error:?}"
    );
    assert_eq!(
        reload(&db, source.id).await,
        before,
        "the half of the save that had been written was kept"
    );
    // The scan-state writes report the same failure as a typed error.
    db.execute_unprepared(
        "DROP TRIGGER refuse_due ON environment_image_sources; \
         ALTER TABLE environment_image_sources RENAME COLUMN last_scan_error TO moved",
    )
    .await
    .unwrap();
    for error in [
        service.record_seen(&before, None).await.unwrap_err(),
        service
            .record_failure(&before, "boom", Duration::from_secs(60))
            .await
            .unwrap_err(),
    ] {
        assert!(
            matches!(error, ImageAutomationError::Database { .. }),
            "{error:?}"
        );
    }
}

/// What the source asked for last, what went live last and what failed last
/// are read from its own deployments, not from its neighbours'.
#[tokio::test]
async fn the_history_is_that_of_the_sources_own_deployments() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    assert_eq!(
        service.history(&source).await.unwrap(),
        crate::services::SourceHistory::default()
    );

    // Every deployment is of the same image; `id - 9000` is its attempt.
    let deployment = |id: i32, environment: i32, state: &str, source_id: i32| {
        format!(
            "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 context_vars, created_at, updated_at) \
             VALUES ({id}, {PROJECT}, {environment}, 'shop-{id}', '{state}', '{{}}'::jsonb, \
                 '{{\"image_source_id\": {source_id}, \"image_tag\": \"v{id}\", \
                    \"image_digest\": \"sha256:x\", \"image_attempt\": {}}}'::jsonb, \
                 now(), now())",
            id - 9000
        )
    };
    for statement in [
        deployment(9001, ENVIRONMENT, "stopped", source.id),
        deployment(9002, ENVIRONMENT, "completed", source.id),
        deployment(9003, ENVIRONMENT, "failed", source.id),
        deployment(9004, ENVIRONMENT, "running", source.id),
        deployment(9005, ENVIRONMENT, "failed", source.id + 1),
        deployment(9006, OTHER_ENVIRONMENT, "completed", source.id),
    ] {
        db.execute_unprepared(&statement).await.unwrap();
    }

    let requested = |attempt: &str, digest: &str| {
        format!(
            "UPDATE environment_image_sources SET last_attempt_seq = {attempt}, \
                 last_attempted_digest = '{digest}' WHERE id = {}",
            source.id
        )
    };
    db.execute_unprepared(&requested("4", "sha256:x"))
        .await
        .unwrap();
    let status = service.status(PROJECT, ENVIRONMENT).await.unwrap();
    let history = status.history;
    let newest = history.last_deployment.expect("the last request's");
    assert_eq!(
        (newest.deployment_id, newest.state.as_str()),
        (9004, "running")
    );
    assert_eq!(newest.tag.as_deref(), Some("v9004"));
    assert_eq!(history.last_deployed.expect("live").deployment_id, 9002);
    assert_eq!(history.last_failed.expect("failed").deployment_id, 9003);

    // Stopped: cancelled on its way, torn down after it failed, or replaced
    // after it went live. Only its jobs tell which.
    db.execute_unprepared(&deployment(9007, ENVIRONMENT, "stopped", source.id))
        .await
        .unwrap();
    let live_and_failed = || async {
        let status = service.status(PROJECT, ENVIRONMENT).await.unwrap();
        (
            status.history.last_deployed.expect("live").deployment_id,
            status.history.last_failed.expect("failed").deployment_id,
        )
    };
    let job = |job_id: &str, status: i32| {
        format!(
            "INSERT INTO deployment_jobs (deployment_id, job_id, job_type, name, status, \
                 log_id, created_at, updated_at) \
             VALUES (9007, '{job_id}', 'Job', 'Job', {status}, 'log-{job_id}', now(), now())"
        )
    };
    assert_eq!(live_and_failed().await, (9002, 9003));
    db.execute_unprepared(&job("deploy_container", 4))
        .await
        .unwrap();
    assert_eq!(live_and_failed().await, (9002, 9007));
    // One that went live and whose later, optional work failed did go live.
    db.execute_unprepared(&job("mark_deployment_complete", 3))
        .await
        .unwrap();
    assert_eq!(live_and_failed().await, (9007, 9003));
    db.execute_unprepared(
        "DELETE FROM deployment_jobs WHERE deployment_id = 9007; \
         DELETE FROM deployments WHERE id = 9007",
    )
    .await
    .unwrap();

    // The same image was asked for again and has no deployment yet: how the
    // earlier one went is not how this one did.
    db.execute_unprepared(&requested("5", "sha256:x"))
        .await
        .unwrap();
    let history = service.status(PROJECT, ENVIRONMENT).await.unwrap().history;
    assert_eq!(history.last_deployment, None);
    assert_eq!(history.last_deployed.expect("live").deployment_id, 9002);

    // After a rollback no request is on its way, and the image tells. Not
    // when the rollback retired a request that never got its deployment: the
    // one there is of that image is an earlier request's.
    for (digest, settled_at, shown) in [
        ("sha256:x", "now()", Some(9004)),
        ("sha256:y", "now()", None),
        ("sha256:x", "NULL", None),
    ] {
        db.execute_unprepared(&format!(
            "{}; UPDATE environment_image_sources SET last_attempt_settled_at = {settled_at} \
             WHERE id = {}",
            requested("NULL", digest),
            source.id
        ))
        .await
        .unwrap();
        let history = service.status(PROJECT, ENVIRONMENT).await.unwrap().history;
        assert_eq!(history.last_deployment.map(|d| d.deployment_id), shown);
    }

    // A rollback in the moment between the creation of a request's deployment
    // and its planning, when the attempt is not settled yet: the deployment
    // is still what the request led to. Of attempt 5 there is none: neither
    // the neighbour's nor the older one of the same image is its deployment.
    for (attempt, shown) in [("4", Some(9004)), ("5", None)] {
        db.execute_unprepared(&format!(
            "{}; UPDATE environment_image_sources SET last_attempt_settled_at = NULL \
             WHERE id = {}",
            requested(attempt, "sha256:x"),
            source.id
        ))
        .await
        .unwrap();
        sources::stop_for_rollback(db.as_ref(), PROJECT, ENVIRONMENT)
            .await
            .unwrap();
        let status = service.status(PROJECT, ENVIRONMENT).await.unwrap();
        assert_eq!(
            status.history.last_deployment.map(|d| d.deployment_id),
            shown,
            "attempt {attempt}"
        );
        assert_eq!(reload(&db, source.id).await.last_attempt_seq, None);
    }
}

/// A rollback pauses the source of a protected environment and of the one
/// named production, and no other. Everywhere it retires the attempt whose
/// deployment may still be on its way. A source a person paused keeps being
/// theirs, and the neighbour is untouched.
#[tokio::test]
async fn a_rollback_pauses_only_where_people_depend_on_it() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    let neighbour = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    for (name, protected, paused, reason, pauses) in [
        ("staging", false, false, None, false),
        ("staging", true, false, Some("rollback"), true),
        ("Production", false, false, Some("rollback"), true),
        ("Production", true, true, None, false),
    ] {
        db.execute_unprepared(&format!(
            "UPDATE environments SET name = '{name}', slug = lower('{name}'), \
                 protected = {protected} WHERE id = {ENVIRONMENT}; \
             UPDATE environment_image_sources SET paused = {paused}, pause_reason = NULL, \
                 last_attempt_seq = 3, last_attempted_digest = 'sha256:x' WHERE id = {}",
            source.id
        ))
        .await
        .unwrap();
        let before = reload(&db, source.id).await;

        let paused_now = sources::stop_for_rollback(db.as_ref(), PROJECT, ENVIRONMENT)
            .await
            .unwrap();

        let what = format!("{name}, protected {protected}, paused {paused}");
        assert_eq!(paused_now, pauses.then_some(source.id), "{what}");
        let after = reload(&db, source.id).await;
        assert_eq!(after.paused, paused || pauses, "{what}");
        assert_eq!(after.pause_reason.as_deref(), reason, "{what}");
        assert_eq!(after.generation, before.generation + i32::from(pauses));
        assert_eq!(after.claim_seq, before.claim_seq + 1, "{what}");
        assert_eq!(after.last_attempt_seq, None, "{what}");
        assert_eq!(after.last_attempted_digest.as_deref(), Some("sha256:x"));
    }
    assert_eq!(reload(&db, neighbour.id).await, neighbour);

    // The request was given back because something was in its way, and the
    // rollback came next. The image was asked for before the rollback all the
    // same, so resuming does not deploy it.
    db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET last_attempt_seq = NULL, \
             last_attempted_tag = NULL, last_attempted_digest = NULL, \
             last_seen_tag = 'v2', last_seen_digest = 'sha256:y' WHERE id = {}",
        source.id
    ))
    .await
    .unwrap();
    sources::stop_for_rollback(db.as_ref(), PROJECT, ENVIRONMENT)
        .await
        .unwrap();
    let after = reload(&db, source.id).await;
    assert_eq!(after.last_attempted_tag.as_deref(), Some("v2"));
    assert_eq!(after.last_attempted_digest.as_deref(), Some("sha256:y"));

    // An environment that follows nothing, and one of another project.
    service
        .delete(PROJECT, ENVIRONMENT, &shown_version(&service).await)
        .await
        .unwrap();
    for (project, environment) in [(PROJECT, ENVIRONMENT), (PROJECT + 1, OTHER_ENVIRONMENT)] {
        let paused = sources::stop_for_rollback(db.as_ref(), project, environment)
            .await
            .unwrap();
        assert_eq!(paused, None);
    }
    assert_eq!(reload(&db, neighbour.id).await, neighbour);
}

/// What a scan is told before it asks for a deployment (ADR-136): refused
/// only where the environment is protected and approvals are on, and an
/// unprotected one never reads the settings.
#[tokio::test]
async fn an_image_needs_a_second_person_only_where_a_deployment_by_hand_does() {
    use temps_entities::environments;
    let now = chrono::Utc::now();
    let environment = |protected| environments::Model {
        id: ENVIRONMENT,
        project_id: PROJECT,
        name: "Production".to_string(),
        slug: "production".to_string(),
        subdomain: "shop-production".to_string(),
        last_deployment: None,
        host: String::new(),
        upstreams: Default::default(),
        created_at: now,
        updated_at: now,
        current_deployment_id: None,
        branch: None,
        deleted_at: None,
        deployment_config: None,
        is_preview: false,
        protected,
        sleeping: false,
        attack_mode: None,
        shield_mode: None,
        shield_exempt_paths: Default::default(),
        force_https: None,
        last_activity_at: None,
        ingress_mode: Default::default(),
        egress_recording: false,
        credential_delivery: Default::default(),
        workload_mode: Default::default(),
    };
    let settings = |enabled| approval_settings::Model {
        id: approval_settings::SETTINGS_ROW_ID,
        enabled,
        approver_mfa_min_age_hours: 24,
        request_ttl_hours: 24,
        updated_by: None,
        created_at: now,
        updated_at: now,
    };
    let source = sources::Model {
        id: 1,
        project_id: PROJECT,
        environment_id: ENVIRONMENT,
        registry_host: "ghcr.io".to_string(),
        repository: "org/app".to_string(),
        policy: "tag".to_string(),
        tag: Some("latest".to_string()),
        semver_range: None,
        tag_pattern: None,
        interval_seconds: 300,
        paused: false,
        pause_reason: None,
        generation: 0,
        claim_seq: 1,
        next_scan_at: now,
        registry_wait_until: None,
        consecutive_failures: 0,
        last_scan_at: None,
        last_scan_status: None,
        last_scan_error: None,
        last_seen_tag: None,
        last_seen_digest: None,
        last_attempted_tag: None,
        last_attempted_digest: None,
        last_attempted_at: None,
        last_attempt_seq: None,
        last_attempt_settled_at: None,
        last_attempt_resent_at: None,
        configured_by: None,
        created_at: now,
        updated_at: now,
    };

    for (protected, approvals, refused) in [
        (true, Some(true), true),
        (true, Some(false), false),
        // No answer is scripted for the settings: reading them would fail.
        (false, None, false),
    ] {
        let mut db = sea_orm::MockDatabase::new(DatabaseBackend::Postgres)
            .append_query_results([vec![environment(protected)]]);
        if let Some(enabled) = approvals {
            db = db.append_query_results([vec![settings(enabled)]]);
        }
        let service = ImageSourceService::new(Arc::new(db.into_connection()));

        let answer = service
            .refuse_unapproved(&source, "ghcr.io/org/app@sha256:abc")
            .await;

        match answer {
            Err(error @ ImageAutomationError::NeedsSecondPerson { .. }) if refused => {
                let message = error.to_string();
                assert!(message.contains("'Production'"), "{message}");
                assert!(message.contains("ghcr.io/org/app@sha256:abc"), "{message}");
            }
            Ok(()) if !refused => {}
            other => panic!("protected {protected}, approvals {approvals:?}: {other:?}"),
        }
    }
}
