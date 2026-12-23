// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use super::*;
use crate::image_ref::ImageRefError;
use crate::policy::PolicyError;
use crate::test_support::{
    database, digest, follow_tag, reload, resolved, saved_source, ENVIRONMENT, OTHER_ENVIRONMENT,
    PROJECT, USER,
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
        .put(PROJECT, ENVIRONMENT, no_tag, None)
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
            .put(PROJECT, ENVIRONMENT, config, None)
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
    saved_source(&service).await;

    // Project 7102 exists, but ENVIRONMENT is project 7101's.
    for error in [
        service.get(7102, ENVIRONMENT).await.unwrap_err(),
        service
            .put(7102, ENVIRONMENT, follow_tag("nginx", "stable"), None)
            .await
            .unwrap_err(),
        service.delete(7102, ENVIRONMENT).await.unwrap_err(),
        service
            .request_sync(7102, ENVIRONMENT, true)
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
        .put(999_999, ENVIRONMENT, follow_tag("nginx", "stable"), None)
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
        .put(PROJECT, ENVIRONMENT, follow_tag("nginx", "stable"), None)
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
        .put(PROJECT, ENVIRONMENT, follow_tag("nginx", "stable"), None)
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
    assert!(service
        .mark_attempted(&source, &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .is_some());

    let mut slower = follow_tag("ghcr.io/org/app", "latest");
    slower.interval_seconds = Some(900);
    slower.paused = true;
    let saved = service
        .put(PROJECT, ENVIRONMENT, slower, Some(USER))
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

    let retargeted = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "stable"),
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    assert_eq!(retargeted.generation, source.generation + 2);
    assert_eq!(retargeted.last_attempted_digest, None);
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
        .put(PROJECT, ENVIRONMENT, daily, Some(USER))
        .await
        .unwrap();
    // The claim schedules the next scan about a day ahead.
    let claimed = service.claim_due(8).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert!((claimed[0].next_scan_at - chrono::Utc::now()).num_seconds() > 70_000);

    let mut every_minute = follow_tag("ghcr.io/org/app", "latest");
    every_minute.interval_seconds = Some(60);
    let faster = service
        .put(PROJECT, ENVIRONMENT, every_minute, Some(USER))
        .await
        .unwrap()
        .after;
    assert_eq!(faster.interval_seconds, 60);
    within(faster.next_scan_at, 60, 5);

    // A longer interval moves nothing: the next claim applies it.
    let mut hourly = follow_tag("ghcr.io/org/app", "latest");
    hourly.interval_seconds = Some(3600);
    let slower = service
        .put(PROJECT, ENVIRONMENT, hourly, Some(USER))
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
        .put(PROJECT, ENVIRONMENT, two_hourly, Some(USER))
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
                .put(PROJECT, ENVIRONMENT, with_interval(seconds), Some(USER))
                .await
                .unwrap()
                .after
        }
    };
    save(86_400).await;
    assert_eq!(service.claim_due(8).await.unwrap().len(), 1);

    // The registry answers 429 and asks for an hour.
    service
        .defer_registry("ghcr.io", Duration::from_secs(3600))
        .await
        .unwrap();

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
        .put(PROJECT, ENVIRONMENT, elsewhere, Some(USER))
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
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    let removed = service.delete(PROJECT, ENVIRONMENT).await.unwrap();

    assert_eq!(removed.id, source.id);
    assert_eq!(service.get(PROJECT, ENVIRONMENT).await.unwrap(), None);
    assert_eq!(
        service.get(PROJECT, OTHER_ENVIRONMENT).await.unwrap(),
        Some(neighbour)
    );
    let again = service.delete(PROJECT, ENVIRONMENT).await.unwrap_err();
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
    assert_eq!(service.claim_due(8).await.unwrap().len(), 1);
    assert!(service
        .mark_attempted(&source, &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .is_some());
    assert!(service.claim_due(8).await.unwrap().is_empty());

    let synced = service
        .request_sync(PROJECT, ENVIRONMENT, false)
        .await
        .unwrap();
    assert_eq!(synced.last_attempted_digest, Some(digest('a')));
    assert_eq!(synced.generation, source.generation + 1);
    assert_eq!(service.claim_due(8).await.unwrap().len(), 1);

    let redeploy = service
        .request_sync(PROJECT, ENVIRONMENT, true)
        .await
        .unwrap();
    assert_eq!(redeploy.last_attempted_digest, None);
    assert_eq!(redeploy.last_attempted_tag, None);
    assert_eq!(
        redeploy.last_seen_digest,
        Some(digest('a')),
        "what was seen is history, not a decision"
    );

    let mut paused = follow_tag("ghcr.io/org/app", "latest");
    paused.paused = true;
    service
        .put(PROJECT, ENVIRONMENT, paused, Some(USER))
        .await
        .unwrap();
    let refused = service
        .request_sync(PROJECT, ENVIRONMENT, false)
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

    assert!(service
        .mark_attempted(&source, &image)
        .await
        .unwrap()
        .is_some());
    assert!(
        !service
            .mark_attempted(&source, &image)
            .await
            .unwrap()
            .is_some(),
        "the second scan that resolved the same digest must not deploy"
    );

    let stored = reload(&db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert_eq!(stored.last_attempted_tag.as_deref(), Some("latest"));
    assert_eq!(stored.last_seen_digest, Some(digest('a')));
    assert_eq!(stored.last_scan_status.as_deref(), Some("ok"));
    assert!(stored.last_attempted_at.is_some());

    // A different digest is a new attempt.
    assert!(service
        .mark_attempted(&stored, &resolved("latest", &digest('b')))
        .await
        .unwrap()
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
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    let image = resolved("latest", &digest('a'));

    assert!(!service
        .mark_attempted(&stale, &image)
        .await
        .unwrap()
        .is_some());
    service.record_seen(&stale, Some(&image)).await.unwrap();
    service
        .record_failure(&stale, "boom", Duration::from_secs(600))
        .await
        .unwrap();

    assert_eq!(reload(&db, stale.id).await, current);
}

#[tokio::test]
async fn a_released_attempt_restores_what_was_attempted_before() {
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
    let next = resolved("latest", &digest('b'));
    let attempted_at = service
        .mark_attempted(&before, &next)
        .await
        .unwrap()
        .expect("a digest not attempted yet");

    service
        .release_attempt(&before, &next, attempted_at)
        .await
        .unwrap();

    let after = reload(&db, source.id).await;
    assert_eq!(after.last_attempted_digest, Some(digest('a')));
    assert!(
        service
            .mark_attempted(&after, &next)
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
    service
        .record_failure(&source, "again", Duration::from_secs(1200))
        .await
        .unwrap();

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
            Some(USER),
        )
        .await
        .unwrap()
        .after;

    service
        .defer_registry("ghcr.io", Duration::from_secs(600))
        .await
        .unwrap();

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
        .defer_registry("ghcr.io", Duration::from_secs(600))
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
    paused_config.paused = true;
    let paused = service
        .put(PROJECT, OTHER_ENVIRONMENT, paused_config, Some(USER))
        .await
        .unwrap()
        .after;

    service
        .defer_registry("ghcr.io", Duration::from_secs(900))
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
        .request_sync(PROJECT, ENVIRONMENT, false)
        .await
        .unwrap();
    within(synced.next_scan_at, 900, 10);

    // The paused source is resumed.
    let resumed = service
        .put(
            PROJECT,
            OTHER_ENVIRONMENT,
            follow_tag("ghcr.io/org/api", "latest"),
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
        .defer_registry("ghcr.io", Duration::from_secs(900))
        .await
        .unwrap();

    let moved = service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("nginx", "stable"),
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

/// Two scans of one source can overlap when a registry answers slower than
/// the interval. The one that finishes last may hold the older answer: it
/// must not put its digest over the one attempted meanwhile.
#[tokio::test]
async fn a_scan_that_finishes_after_a_newer_attempt_marks_nothing() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let service = ImageSourceService::new(db.clone());
    let source = saved_source(&service).await;
    assert!(service
        .mark_attempted(&source, &resolved("latest", &digest('a')))
        .await
        .unwrap()
        .is_some());
    // Both scans claimed the source while it held digest `a`.
    let claimed = reload(&db, source.id).await;

    assert!(service
        .mark_attempted(&claimed, &resolved("latest", &digest('c')))
        .await
        .unwrap()
        .is_some());
    assert!(
        !service
            .mark_attempted(&claimed, &resolved("latest", &digest('b')))
            .await
            .unwrap()
            .is_some(),
        "the slower scan read the registry before `c` was pushed"
    );

    let stored = reload(&db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('c')));
    assert_eq!(stored.generation, claimed.generation);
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
        .put(PROJECT, ENVIRONMENT, slower, Some(USER))
        .await
        .unwrap()
        .after;
    assert_ne!(saved.generation, source.generation);
    assert_eq!(saved.last_attempted_digest, Some(digest('a')));

    service
        .release_attempt(&source, &first, first_at)
        .await
        .unwrap();
    let released = reload(&db, source.id).await;
    assert_eq!(
        released.last_attempted_digest, None,
        "the digest nobody queued is tried again by the next scan"
    );
    assert_eq!(released.interval_seconds, 1800);

    // A later attempt of another digest is not this one's to release.
    let second = resolved("latest", &digest('b'));
    assert!(service
        .mark_attempted(&released, &second)
        .await
        .unwrap()
        .is_some());
    service
        .release_attempt(&source, &first, first_at)
        .await
        .unwrap();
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
        .request_sync(PROJECT, ENVIRONMENT, true)
        .await
        .unwrap();
    assert_eq!(again.last_attempted_digest, None);
    let second_at = service
        .mark_attempted(&again, &image)
        .await
        .unwrap()
        .expect("a redeploy attempts the digest again");
    assert_ne!(first_at, second_at);

    service
        .release_attempt(&source, &image, first_at)
        .await
        .unwrap();
    let stored = reload(&db, source.id).await;
    assert_eq!(
        stored.last_attempted_digest,
        Some(digest('a')),
        "the second attempt was queued and stays recorded"
    );
    assert_eq!(stored.last_attempted_at, Some(second_at));

    // The attempt's own scan can still release it.
    service
        .release_attempt(&again, &image, second_at)
        .await
        .unwrap();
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
        .request_sync(PROJECT, ENVIRONMENT, false)
        .await
        .unwrap();
    assert!(due(source.id).await, "a sync makes it due immediately");

    service.claim_due(8).await.unwrap();
    service
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "stable"),
            Some(USER),
        )
        .await
        .unwrap();
    assert!(due(source.id).await, "retargeting makes it due immediately");
}
