// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

use sea_orm::{ConnectionTrait, DatabaseConnection};

use super::*;
use crate::test_support::{
    claim, database, digest, follow_tag, reload, resolved, saved_source, shown_version,
    AnonymousAccess, RecordingAudit, RecordingNotifications, RecordingQueue, ScriptedRegistry,
    ENVIRONMENT, OTHER_ENVIRONMENT, PROJECT, USER,
};

struct Harness {
    db: Arc<DatabaseConnection>,
    sources: Arc<ImageSourceService>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
    audit: Arc<RecordingAudit>,
    notifications: Arc<RecordingNotifications>,
    reconciler: Arc<ImageReconciler>,
}

fn harness(
    db: Arc<DatabaseConnection>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
) -> Harness {
    harness_gated_by(db, registry, queue, temps_core::WorkloadSources::default())
}

fn harness_gated_by(
    db: Arc<DatabaseConnection>,
    registry: Arc<ScriptedRegistry>,
    queue: Arc<RecordingQueue>,
    workload_sources: temps_core::WorkloadSources,
) -> Harness {
    let sources =
        Arc::new(ImageSourceService::new(db.clone()).with_workload_sources(workload_sources));
    let audit = RecordingAudit::new();
    let notifications = Arc::new(RecordingNotifications::default());
    let reconciler = Arc::new(ImageReconciler::new(
        sources.clone(),
        registry.clone(),
        Arc::new(AnonymousAccess),
        queue.clone(),
        audit.clone(),
        Some(notifications.clone()),
    ));
    Harness {
        db,
        sources,
        registry,
        queue,
        audit,
        notifications,
        reconciler,
    }
}

/// Make every source due again, as if its interval had passed.
async fn interval_passes(db: &DatabaseConnection) {
    db.execute_unprepared(
        "UPDATE environment_image_sources SET next_scan_at = now() - interval '1 second'",
    )
    .await
    .expect("make sources due");
}

fn rate_limited(retry_after_seconds: Option<u64>) -> RegistryError {
    RegistryError::RateLimited {
        host: "ghcr.io".to_string(),
        retry_after_seconds,
    }
}

#[tokio::test]
async fn a_new_digest_queues_one_pinned_deployment_and_says_who_did_not_do_it() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    assert_eq!(h.reconciler.tick().await.unwrap(), 1);

    let pinned = format!("ghcr.io/org/app@{}", digest('a'));
    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 1);
    let job = &jobs[0];
    assert_eq!(job.project_id, PROJECT);
    assert_eq!(job.target_environment_id, Some(ENVIRONMENT));
    assert_eq!(job.image_ref, pinned, "deployed by digest, never by tag");
    assert!(
        !job.docker_socket_authorized,
        "an automated deployment carries no authority over host Docker access"
    );
    assert_eq!(job.recovery_of_deployment_id, None);
    assert_eq!(
        job.image_automation,
        Some(ImageAutomationTrigger {
            source_id: source.id,
            tag: "latest".to_string(),
            digest: digest('a'),
            attempt: 1,
        }),
        "the request names its attempt: the number of the claim that found the digest"
    );

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert_eq!(stored.last_attempt_seq, Some(1));
    assert_eq!(
        stored.last_attempt_settled_at, None,
        "settled by whoever creates the deployment"
    );
    assert_eq!(stored.last_scan_status.as_deref(), Some("ok"));

    let entries = h.audit.entries();
    assert_eq!(entries.len(), 1);
    let (operation, user_id, body) = &entries[0];
    assert_eq!(operation, "IMAGE_AUTOMATION_DEPLOYMENT_REQUESTED");
    assert_eq!(*user_id, None, "nobody deployed this");
    assert!(body.contains(&digest('a')), "{body}");
    assert!(
        body.contains(&format!(r#""configured_by":{USER}"#)),
        "{body}"
    );
    assert_eq!(
        h.registry.calls(),
        vec![("ghcr.io/org/app".to_string(), None)]
    );
}

#[tokio::test]
async fn an_unchanged_registry_deploys_nothing_more() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();

    assert_eq!(
        h.reconciler.tick().await.unwrap(),
        0,
        "not due again until its interval has passed"
    );
    interval_passes(&h.db).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);
    interval_passes(&h.db).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);

    assert_eq!(h.queue.image_jobs().len(), 1);
    assert_eq!(h.audit.entries().len(), 1);
    assert_eq!(h.registry.calls().len(), 3);
}

/// ADR-140 D4. An operator rolled the environment back because the new image
/// is bad. The registry still serves that image; the poller must leave the
/// rollback alone until something new is pushed.
#[tokio::test]
async fn a_rollback_is_not_undone_until_the_registry_changes() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 1);

    // The rollback: the environment now runs the previous image again.
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-3', 'completed', \
             '{{\"isRollback\": true}}'::jsonb, 'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}",
        digest('a')
    ))
    .await
    .unwrap();

    for _ in 0..3 {
        interval_passes(&h.db).await;
        let claimed = h.sources.claim_due(8).await.unwrap();
        assert_eq!(h.reconciler.scan(&claimed[0]).await, ScanOutcome::Unchanged);
    }
    assert_eq!(
        h.queue.image_jobs().len(),
        1,
        "the rolled-back environment was re-upgraded"
    );

    // A fix is pushed.
    h.registry.serve(Ok(Some(resolved("latest", &digest('c')))));
    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(
        jobs[1].image_ref,
        format!("ghcr.io/org/app@{}", digest('c'))
    );
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('c'))
    );
}

/// ADR-140 D5. Two control-plane processes share one database.
#[tokio::test]
async fn two_reconcilers_on_one_database_deploy_once() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let registry = ScriptedRegistry::serving("latest", &digest('a'));
    let queue = RecordingQueue::new();
    let first = harness(db.clone(), registry.clone(), queue.clone());
    let second = harness(db.clone(), registry.clone(), queue.clone());
    saved_source(&first.sources).await;

    let (a, b) = tokio::join!(first.reconciler.tick(), second.reconciler.tick());

    assert_eq!(a.unwrap() + b.unwrap(), 1, "one of them claimed the source");
    assert_eq!(queue.image_jobs().len(), 1);
    assert_eq!(
        registry.calls().len(),
        1,
        "and only that one asked the registry"
    );
}

/// The claim is the first guard. The compare-and-set on the attempted digest
/// is the second: even two scans holding the same row deploy once.
#[tokio::test]
async fn two_scans_of_the_same_row_deploy_once() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    let (a, b) = tokio::join!(h.reconciler.scan(&source), h.reconciler.scan(&source));

    let mut outcomes = [a, b];
    outcomes.sort_by_key(|outcome| matches!(outcome, ScanOutcome::Superseded));
    assert_eq!(
        outcomes,
        [
            ScanOutcome::Deployed {
                image_ref: format!("ghcr.io/org/app@{}", digest('a'))
            },
            ScanOutcome::Superseded,
        ]
    );
    assert_eq!(h.queue.image_jobs().len(), 1);
}

#[tokio::test]
async fn a_source_repointed_during_its_scan_deploys_nothing_from_that_scan() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let read_by_the_scan = saved_source(&h.sources).await;
    let repointed = h
        .sources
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

    assert_eq!(
        h.reconciler.scan(&read_by_the_scan).await,
        ScanOutcome::Superseded
    );

    assert!(h.queue.image_jobs().is_empty());
    assert_eq!(reload(&h.db, repointed.id).await, repointed);
}

#[tokio::test]
async fn an_environment_already_running_the_digest_is_recorded_not_redeployed() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', '{{}}'::jsonb, \
             'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}",
        digest('a')
    ))
    .await
    .unwrap();

    assert_eq!(
        h.reconciler.scan(&source).await,
        ScanOutcome::AlreadyRunning
    );

    assert!(h.queue.image_jobs().is_empty());
    assert!(h.audit.entries().is_empty());
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('a'))
    );
}

#[tokio::test]
async fn the_new_deployment_keeps_the_command_and_health_check_of_the_old_one() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', \
             '{{\"healthCheckPath\": \"/healthz\", \"command\": [\"serve\"]}}'::jsonb, \
             'ghcr.io/org/app:latest', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();

    h.reconciler.tick().await.unwrap();

    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].health_check_path.as_deref(), Some("/healthz"));
    assert_eq!(jobs[0].command, Some(vec!["serve".to_string()]));
}

#[tokio::test]
async fn no_qualifying_tag_is_shown_and_deploys_nothing() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Ok(None)]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    assert_eq!(h.reconciler.scan(&source).await, ScanOutcome::NoMatchingTag);

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_scan_status.as_deref(), Some("no_match"));
    assert_eq!(stored.last_seen_tag, None);
    assert_eq!(stored.consecutive_failures, 0);
    assert!(h.queue.image_jobs().is_empty());
}

#[tokio::test]
async fn a_failing_registry_backs_off_and_a_recovery_resets_it() {
    let Some(test) = database().await else { return };
    let unreachable = RegistryError::Transport {
        host: "ghcr.io".to_string(),
        operation: "resolve the tag's digest",
        reason: "the connection could not be established".to_string(),
    };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(unreachable.clone())]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    let mut waits = Vec::new();
    for _ in 0..3 {
        interval_passes(&h.db).await;
        let claimed = h.sources.claim_due(8).await.unwrap();
        assert!(matches!(
            h.reconciler.scan(&claimed[0]).await,
            ScanOutcome::Failed { .. }
        ));
        let stored = reload(&h.db, source.id).await;
        waits.push((stored.next_scan_at - chrono::Utc::now()).num_seconds());
    }

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.consecutive_failures, 3);
    assert_eq!(stored.last_scan_status.as_deref(), Some("failed"));
    assert_eq!(
        stored.last_scan_error.as_deref(),
        Some(unreachable.to_string().as_str())
    );
    for (wait, expected) in waits.iter().zip([300, 600, 1200]) {
        assert!((wait - expected).abs() <= 10, "{waits:?}");
    }
    assert!(h.queue.image_jobs().is_empty());

    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    let recovered = reload(&h.db, source.id).await;
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(recovered.last_scan_error, None);
    assert_eq!(h.queue.image_jobs().len(), 1);
}

#[tokio::test]
async fn a_rate_limit_holds_back_every_source_on_that_registry_only() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(900)))]),
        RecordingQueue::new(),
    );
    let limited = saved_source(&h.sources).await;
    let same_registry = h
        .sources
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

    assert!(matches!(
        h.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));

    let seconds_until = |at: chrono::DateTime<chrono::Utc>| (at - chrono::Utc::now()).num_seconds();
    assert!(
        (seconds_until(reload(&h.db, limited.id).await.next_scan_at) - 900).abs() <= 10,
        "the wait the registry asked for wins over the one-interval backoff"
    );
    assert!(
        (seconds_until(reload(&h.db, same_registry.id).await.next_scan_at) - 900).abs() <= 10,
        "its neighbour on the same registry waits too"
    );
    assert_eq!(
        reload(&h.db, same_registry.id).await.consecutive_failures,
        0,
        "waiting is not failing"
    );

    // A source on another registry is not held back. The limit is met again
    // by another control plane: this one no longer asks that registry.
    let hub = h
        .sources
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
    let elsewhere = harness(
        h.db.clone(),
        ScriptedRegistry::new([Err(rate_limited(Some(900)))]),
        RecordingQueue::new(),
    );
    assert!(matches!(
        elsewhere.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));
    assert!(seconds_until(reload(&h.db, hub.id).await.next_scan_at) <= 5);
}

/// Sources are claimed in batches. Once one of a batch is told to wait, the
/// rest of the batch on that registry is not sent there either, and is not
/// counted as failing; a source on another registry is still scanned.
#[tokio::test]
async fn a_source_claimed_before_its_registry_asked_to_wait_is_not_sent_there() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([
            Err(rate_limited(Some(900))),
            Ok(Some(resolved("stable", &digest('a')))),
        ]),
        RecordingQueue::new(),
    );
    let limited = saved_source(&h.sources).await;
    let same_registry = h
        .sources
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

    assert!(matches!(
        h.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));
    assert_eq!(
        h.reconciler.scan(&same_registry).await,
        ScanOutcome::RegistryWaiting
    );

    assert_eq!(h.registry.calls().len(), 1, "the registry was asked once");
    let waiting = reload(&h.db, same_registry.id).await;
    assert_eq!(waiting.consecutive_failures, 0);
    assert_eq!(waiting.last_scan_status, None);
    let wait = (waiting.next_scan_at - chrono::Utc::now()).num_seconds();
    assert!((wait - 900).abs() <= 10, "{wait}");

    let hub = h
        .sources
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
    assert!(matches!(
        h.reconciler.scan(&hub).await,
        ScanOutcome::Deployed { .. }
    ));
}

/// Two control planes scan one source at once: the claim of the first ran
/// out while it waited for the registry, and the second claimed the source
/// again. The one that asked first answers last, with what the tag was
/// before. Whatever it holds, it deploys nothing and stores nothing.
#[tokio::test]
async fn a_scan_that_outlived_its_claim_deploys_nothing_and_stores_nothing() {
    let Some(test) = database().await else { return };
    let faster = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Ok(None)]),
        RecordingQueue::new(),
    );
    let slower = harness(
        faster.db.clone(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&faster.sources).await;
    let older = claim(&faster.sources, &faster.db, source.id).await;
    let newer = claim(&faster.sources, &faster.db, source.id).await;

    // The newer scan finds that the tag was withdrawn.
    assert_eq!(
        faster.reconciler.scan(&newer).await,
        ScanOutcome::NoMatchingTag
    );
    let settled = reload(&faster.db, source.id).await;

    // The older one still holds the digest the tag had.
    assert_eq!(
        slower.reconciler.scan(&older).await,
        ScanOutcome::Superseded
    );
    assert!(
        slower.queue.image_jobs().is_empty(),
        "the withdrawn digest was queued for deployment"
    );
    // Or it fails late, or is told to wait: neither replaces what the newer
    // scan stored.
    slower.registry.serve(Err(RegistryError::Transport {
        host: "ghcr.io".to_string(),
        operation: "resolve the tag's digest",
        reason: "timed out".to_string(),
    }));
    assert_eq!(
        slower.reconciler.scan(&older).await,
        ScanOutcome::Superseded
    );
    slower.registry.serve(Err(rate_limited(Some(900))));
    assert_eq!(
        slower.reconciler.scan(&older).await,
        ScanOutcome::Superseded
    );
    let after = reload(&faster.db, source.id).await;
    assert_eq!(after, settled);
    assert_eq!(after.last_scan_status.as_deref(), Some("no_match"));
    assert_eq!(after.consecutive_failures, 0);
    assert_eq!(after.registry_wait_until, None);

    // And when the newer scan deploys, the older answer does not follow it.
    faster
        .registry
        .serve(Ok(Some(resolved("latest", &digest('b')))));
    let older = claim(&faster.sources, &faster.db, source.id).await;
    let newer = claim(&faster.sources, &faster.db, source.id).await;
    assert!(matches!(
        faster.reconciler.scan(&newer).await,
        ScanOutcome::Deployed { .. }
    ));
    slower
        .registry
        .serve(Ok(Some(resolved("latest", &digest('a')))));
    assert_eq!(
        slower.reconciler.scan(&older).await,
        ScanOutcome::Superseded
    );
    assert!(slower.queue.image_jobs().is_empty());
    assert_eq!(faster.queue.image_jobs().len(), 1);
    assert_eq!(
        reload(&faster.db, source.id).await.last_attempted_digest,
        Some(digest('b'))
    );
}

/// The environment runs `image`, as deployment `id`.
async fn environment_runs(db: &DatabaseConnection, id: i32, image: &str) {
    db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES ({id}, {PROJECT}, {ENVIRONMENT}, 'shop-{id}', 'completed', '{{}}'::jsonb, \
             '{image}', now(), now()); \
         UPDATE environments SET current_deployment_id = {id} WHERE id = {ENVIRONMENT}"
    ))
    .await
    .expect("current deployment");
}

/// The tag moves from A to B and back to A while B's deployment is still
/// pulling, or waiting for an approval. The environment still runs A, so A
/// looks deployed already; but B is on its way and would go live. A has to
/// be deployed over it, the way any newer deployment replaces an older one.
#[tokio::test]
async fn a_tag_that_moved_away_and_back_is_deployed_over_the_rollout_it_left_behind() {
    let Some(test) = database().await else { return };
    let image = |character: char| format!("ghcr.io/org/app@{}", digest(character));
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    environment_runs(&h.db, 7301, &image('a')).await;
    let scan = || async {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        h.reconciler.scan(&claimed).await
    };
    assert_eq!(scan().await, ScanOutcome::AlreadyRunning);

    // The tag moves to B, and B's deployment starts.
    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
    assert_eq!(
        scan().await,
        ScanOutcome::Deployed {
            image_ref: image('b')
        }
    );
    for state in ["pending", "running", "deploying", "built", "ready"] {
        h.db.execute_unprepared(&format!(
            "DELETE FROM deployments WHERE id = 7302; \
             INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 context_vars, image_name, created_at, updated_at) \
             VALUES (7302, {PROJECT}, {ENVIRONMENT}, 'shop-7302', '{state}', '{{}}'::jsonb, \
                 '{{\"image_source_id\": {}}}'::jsonb, '{}', now(), now())",
            source.id,
            image('b')
        ))
        .await
        .unwrap();
        let before = h.queue.image_jobs().len();

        // The tag moves back to A while B is still on its way.
        h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
        assert_eq!(
            scan().await,
            ScanOutcome::Deployed {
                image_ref: image('a')
            },
            "B is {state}: recording A as already running lets B go live"
        );
        let jobs = h.queue.image_jobs();
        assert_eq!(jobs.len(), before + 1);
        assert_eq!(jobs[before].image_ref, image('a'));

        // And to B again, for the next state.
        h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
        assert!(matches!(scan().await, ScanOutcome::Deployed { .. }));
    }

    // B's deployment ended without going live: A is simply what runs.
    h.db.execute_unprepared("UPDATE deployments SET state = 'cancelled' WHERE id = 7302")
        .await
        .unwrap();
    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    assert_eq!(scan().await, ScanOutcome::AlreadyRunning);
}

/// The same move, but B's request is still in the queue: there is no
/// deployment to replace yet. A is recorded as running, and from then on
/// B's request names an attempt that is no longer the source's latest, which
/// is what the consumer refuses it for.
#[tokio::test]
async fn a_tag_that_moved_back_before_the_other_deployment_existed_leaves_its_request_stale() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    environment_runs(&h.db, 7301, &format!("ghcr.io/org/app@{}", digest('a'))).await;

    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    let queued_for_b = h.queue.image_jobs()[0]
        .image_automation
        .clone()
        .expect("an image trigger");

    h.registry.serve(Ok(Some(resolved("latest", &digest('a')))));
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert_eq!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::AlreadyRunning
    );

    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('a')));
    assert!(stored.last_attempt_settled_at.is_some());
    assert_ne!(
        stored.last_attempt_seq,
        Some(queued_for_b.attempt),
        "B's queued request must no longer name the latest attempt"
    );
    assert_eq!(stored.last_attempt_seq, Some(claimed.claim_seq));
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// A deployment request can be lost between the scan that recorded its
/// attempt and the consumer: the process stops, or the queue is the
/// in-memory one. Later scans see the digest as attempted. After a bounded
/// time without a deployment the request is sent once more, under the same
/// attempt number, and never a third time.
#[tokio::test]
async fn a_deployment_request_that_was_lost_is_sent_once_more_and_only_once() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    let image_ref = format!("ghcr.io/org/app@{}", digest('a'));
    let scan = || async {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        h.reconciler.scan(&claimed).await
    };
    let attempted_minutes_ago = |minutes: u32| {
        let db = h.db.clone();
        async move {
            db.execute_unprepared(&format!(
                "UPDATE environment_image_sources \
                 SET last_attempted_at = now() - interval '{minutes} minutes'"
            ))
            .await
            .expect("age the attempt");
        }
    };

    assert!(matches!(scan().await, ScanOutcome::Deployed { .. }));
    let first = h.queue.image_jobs()[0].image_automation.clone().unwrap();

    // Not yet: the request may simply be waiting its turn.
    attempted_minutes_ago(9).await;
    assert_eq!(scan().await, ScanOutcome::Unchanged);
    assert_eq!(h.queue.image_jobs().len(), 1);

    // The queue refuses the second send: the chance is given back.
    attempted_minutes_ago(11).await;
    h.queue.fail_next(1);
    assert!(matches!(scan().await, ScanOutcome::Failed { .. }));
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempt_resent_at, None);
    assert_eq!(
        stored.last_attempted_digest,
        Some(digest('a')),
        "the attempt itself stays recorded"
    );

    assert_eq!(
        scan().await,
        ScanOutcome::Resent {
            image_ref: image_ref.clone()
        }
    );
    let jobs = h.queue.image_jobs();
    assert_eq!(jobs.len(), 2);
    assert_eq!(jobs[1].image_ref, image_ref);
    assert_eq!(
        jobs[1].image_automation,
        Some(first.clone()),
        "the same attempt, so the consumer still creates one deployment"
    );
    assert!(reload(&h.db, source.id)
        .await
        .last_attempt_resent_at
        .is_some());

    // Once only, however long the deployment stays away.
    attempted_minutes_ago(600).await;
    assert_eq!(scan().await, ScanOutcome::Unchanged);
    assert_eq!(scan().await, ScanOutcome::Unchanged);
    assert_eq!(h.queue.image_jobs().len(), 2);
}

/// A source that is read once a day does not wait a day to find out that a
/// request was lost: a scan that finds the request too young to tell is
/// repeated when it is old enough, and not before the registry's own wait.
/// One whose request arrived, and one that is read more often, keep their
/// schedule.
#[tokio::test]
async fn a_daily_source_sends_a_lost_request_again_the_same_day() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));

    for (settled, next_scan, registry_wait, expected_minutes) in [
        ("NULL", "1 day", "NULL", 6),
        ("NULL", "1 day", "now() + interval '30 minutes'", 30),
        ("NULL", "2 minutes", "NULL", 2),
        ("now()", "1 day", "NULL", 24 * 60),
    ] {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        h.db.execute_unprepared(&format!(
            "UPDATE environment_image_sources SET last_attempt_settled_at = {settled}, \
                 last_attempted_at = now() - interval '4 minutes', \
                 next_scan_at = now() + interval '{next_scan}', \
                 registry_wait_until = {registry_wait}"
        ))
        .await
        .unwrap();
        let stored = reload(&h.db, claimed.id).await;
        assert_eq!(h.reconciler.scan(&stored).await, ScanOutcome::Unchanged);

        let next = reload(&h.db, source.id).await.next_scan_at;
        let seconds = (next - chrono::Utc::now()).num_seconds();
        assert!(
            (expected_minutes * 60 - 45..=expected_minutes * 60).contains(&seconds),
            "settled {settled}, next in {next_scan}, wait {registry_wait}: {seconds} s"
        );
        h.db.execute_unprepared("UPDATE environment_image_sources SET registry_wait_until = NULL")
            .await
            .unwrap();
    }
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// An attempt whose deployment was created is never sent again, and neither
/// is one that is the environment's running image.
#[tokio::test]
async fn an_attempt_that_has_its_deployment_is_never_sent_again() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    // What the consumer does once the deployment is planned.
    h.db.execute_unprepared(
        "UPDATE environment_image_sources SET last_attempt_settled_at = now(), \
             last_attempted_at = now() - interval '2 days'",
    )
    .await
    .unwrap();

    for _ in 0..2 {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        assert_eq!(h.reconciler.scan(&claimed).await, ScanOutcome::Unchanged);
    }
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// A project that refuses images that run as root fails the deployment of a
/// followed image that does. The scanner asked once: the digest stays
/// attempted, the environment keeps what it runs, and scan after scan asks
/// for nothing more, until the registry serves another image.
#[tokio::test]
async fn a_followed_image_whose_deployment_was_refused_is_not_asked_for_again() {
    let Some(test) = database().await else { return };
    let registry = ScriptedRegistry::serving("latest", &digest('b'));
    let h = harness(
        test.connection_arc(),
        registry.clone(),
        RecordingQueue::new(),
    );
    h.db.execute_unprepared(&format!(
        "UPDATE projects SET refuse_root_images = true WHERE id = {PROJECT}; \
         INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             image_name, created_at, updated_at) \
         VALUES (7301, {PROJECT}, {ENVIRONMENT}, 'shop-1', 'completed', '{{}}'::jsonb, \
             'ghcr.io/org/app@{}', now(), now()); \
         UPDATE environments SET current_deployment_id = 7301 WHERE id = {ENVIRONMENT}",
        digest('a')
    ))
    .await
    .unwrap();
    let source = saved_source(&h.sources).await;
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    let attempt = reload(&h.db, source.id)
        .await
        .last_attempt_seq
        .expect("the attempt the scan recorded");

    // The consumer created and planned the attempt's deployment, and the
    // image job refused the image: the deployment failed with that reason and
    // never became the environment's current one.
    h.db.execute_unprepared(&format!(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             context_vars, cancelled_reason, image_name, created_at, updated_at, finished_at) \
         VALUES (7302, {PROJECT}, {ENVIRONMENT}, 'shop-2', 'failed', '{{}}'::jsonb, \
             '{{\"image_source_id\": {}, \"image_attempt\": {attempt}}}'::jsonb, \
             'This project refuses images that run as root', 'ghcr.io/org/app@{}', \
             now(), now(), now()); \
         UPDATE environment_image_sources SET last_attempt_settled_at = now(), \
             last_attempted_at = now() - interval '2 days'",
        source.id,
        digest('b')
    ))
    .await
    .unwrap();

    for _ in 0..3 {
        interval_passes(&h.db).await;
        let claimed = claim(&h.sources, &h.db, source.id).await;
        assert_eq!(h.reconciler.scan(&claimed).await, ScanOutcome::Unchanged);
    }

    assert_eq!(
        h.queue.image_jobs().len(),
        1,
        "the refused image is asked for once, not on every scan"
    );
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, Some(digest('b')));
    assert_eq!(
        stored.consecutive_failures, 0,
        "the scans themselves succeed, so nothing backs off or alarms"
    );
    let running: Option<i32> =
        h.db.query_one(sea_orm::Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            format!("SELECT current_deployment_id FROM environments WHERE id = {ENVIRONMENT}"),
        ))
        .await
        .unwrap()
        .expect("the environment")
        .try_get_by_index(0)
        .unwrap();
    assert_eq!(running, Some(7301), "the environment keeps what it runs");

    // A new image is another attempt, asked for like any other.
    registry.serve(Ok(Some(resolved("latest", &digest('c')))));
    interval_passes(&h.db).await;
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    assert_eq!(h.queue.image_jobs().len(), 2);
}

/// A queue that keeps refusing is a failing scan like any other: each
/// failure waits longer than the one before. Recording the attempt must not
/// reset the count the backoff grows from.
#[tokio::test]
async fn a_queue_that_keeps_refusing_backs_off_like_any_other_failure() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::failing(3),
    );
    let source = saved_source(&h.sources).await;

    let mut waits = Vec::new();
    for _ in 0..3 {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        assert!(matches!(
            h.reconciler.scan(&claimed).await,
            ScanOutcome::Failed { .. }
        ));
        let stored = reload(&h.db, source.id).await;
        assert_eq!(stored.last_attempted_digest, None);
        waits.push((stored.next_scan_at - chrono::Utc::now()).num_seconds());
    }
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.consecutive_failures, 3);
    for (wait, expected) in waits.iter().zip([300, 600, 1200]) {
        assert!((wait - expected).abs() <= 10, "{waits:?}");
    }

    // The queue recovers: the digest is deployed and the count starts over.
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    let recovered = reload(&h.db, source.id).await;
    assert_eq!(recovered.consecutive_failures, 0);
    assert_eq!(recovered.last_scan_status.as_deref(), Some("ok"));
}

/// A source claimed while this process is waiting for its registry is not
/// scanned. It is scanned when the wait ends, not one whole interval after
/// the claim that could not scan it.
#[tokio::test]
async fn a_source_claimed_during_its_registrys_wait_is_scanned_when_the_wait_ends() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(120)))]),
        RecordingQueue::new(),
    );
    let limited = saved_source(&h.sources).await;
    assert!(matches!(
        h.reconciler.scan(&limited).await,
        ScanOutcome::Failed { .. }
    ));
    // Added to the registry afterwards with a daily interval, and claimed as
    // a row that knows of no wait is.
    let mut daily = follow_tag("ghcr.io/org/api", "latest");
    daily.interval_seconds = Some(86_400);
    let added = h
        .sources
        .put(PROJECT, OTHER_ENVIRONMENT, daily, None, Some(USER))
        .await
        .unwrap()
        .after;
    h.db.execute_unprepared(&format!(
        "UPDATE environment_image_sources SET registry_wait_until = NULL WHERE id = {}",
        added.id
    ))
    .await
    .unwrap();
    let claimed = claim(&h.sources, &h.db, added.id).await;
    assert!((claimed.next_scan_at - chrono::Utc::now()).num_seconds() > 70_000);

    assert_eq!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::RegistryWaiting
    );

    let waiting = reload(&h.db, added.id).await;
    let wait = (waiting.next_scan_at - chrono::Utc::now()).num_seconds();
    assert!((wait - 120).abs() <= 10, "{wait}");
    assert_eq!(waiting.consecutive_failures, 0);
    assert_eq!(h.registry.calls().len(), 1);
}

#[tokio::test]
async fn a_rate_limit_with_an_absurd_wait_is_capped() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(rate_limited(Some(u64::MAX)))]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;

    h.reconciler.scan(&source).await;

    let wait = (reload(&h.db, source.id).await.next_scan_at - chrono::Utc::now()).num_seconds();
    assert!((wait - 3600).abs() <= 10, "{wait}");
}

#[tokio::test]
async fn a_deployment_that_could_not_be_queued_is_tried_again() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::failing_once(),
    );
    let source = saved_source(&h.sources).await;

    let outcome = h.reconciler.scan(&source).await;

    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains("queue")),
        "{outcome:?}"
    );
    let stored = reload(&h.db, source.id).await;
    assert_eq!(
        stored.last_attempted_digest, None,
        "a digest that was never queued must not count as attempted"
    );
    assert_eq!(stored.last_scan_status.as_deref(), Some("failed"));
    assert!(h.audit.entries().is_empty());

    interval_passes(&h.db).await;
    h.reconciler.tick().await.unwrap();

    assert_eq!(h.queue.image_jobs().len(), 1);
    assert_eq!(
        reload(&h.db, source.id).await.last_attempted_digest,
        Some(digest('a'))
    );
}

#[tokio::test]
async fn a_project_that_stopped_being_deployable_is_not_deployed() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "UPDATE projects SET hosting = 'external' WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();

    let outcome = h.reconciler.scan(&source).await;

    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains("runs outside")),
        "{outcome:?}"
    );
    assert!(h.queue.image_jobs().is_empty());
    assert_eq!(reload(&h.db, source.id).await.last_attempted_digest, None);
}

/// Nobody is behind a scan, so it deploys nothing where a second person has
/// to agree (ADR-136), says why on the source, and deploys the image once
/// that is no longer needed.
#[tokio::test]
async fn a_scan_does_not_deploy_to_a_protected_environment_while_approvals_are_on() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.db.execute_unprepared(&format!(
        "UPDATE environments SET protected = true WHERE id = {ENVIRONMENT}; \
         UPDATE approval_settings SET enabled = true"
    ))
    .await
    .unwrap();

    for _ in 0..2 {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        let outcome = h.reconciler.scan(&claimed).await;
        assert!(
            matches!(
                &outcome,
                ScanOutcome::Failed { message }
                    if message.contains("second-person approvals are on")
                        && message.contains(&digest('a'))
            ),
            "{outcome:?}"
        );
    }
    assert!(h.queue.image_jobs().is_empty());
    assert!(h.audit.entries().is_empty(), "no deployment was asked for");
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, None);
    assert!(stored
        .last_scan_error
        .is_some_and(|error| error.contains("Deploy the image by hand")));

    h.db.execute_unprepared("UPDATE approval_settings SET enabled = false")
        .await
        .unwrap();
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// A scan asks whether the image it found may run in its environment, as a
/// person who deploys it is asked: nothing is queued, the source says why, and
/// the image is deployed once it is allowed.
#[tokio::test]
async fn a_scan_does_not_deploy_an_image_that_may_not_run_there() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(test) = database().await else { return };
    let refuses = Arc::new(AtomicBool::new(true));
    let gate = {
        let refuses = refuses.clone();
        move |scope: temps_core::WorkloadSourceScope, asked: &[temps_core::WorkloadSource]| {
            assert_eq!(scope.project_id, Some(PROJECT));
            assert_eq!(scope.environment_id, Some(ENVIRONMENT));
            let [temps_core::WorkloadSource::Image { reference, .. }] = asked else {
                panic!("one image is asked about, not {asked:?}");
            };
            assert!(reference.ends_with(&digest('a')), "{reference}");
            if refuses.load(Ordering::SeqCst) {
                temps_core::GateDecision::Block {
                    reason: "Images from this registry are not accepted".to_string(),
                }
            } else {
                temps_core::GateDecision::Allow
            }
        }
    };
    let h = harness_gated_by(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
        temps_core::WorkloadSources::gated_by(Arc::new(gate)),
    );
    let source = saved_source(&h.sources).await;

    let outcome = h.reconciler.scan(&source).await;
    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains("not accepted")),
        "{outcome:?}"
    );
    assert!(h.queue.image_jobs().is_empty());
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, None);
    assert!(stored
        .last_scan_error
        .is_some_and(|error| error.contains("not accepted")));

    refuses.store(false, Ordering::SeqCst);
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    assert_eq!(h.queue.image_jobs().len(), 1);
}

/// The check is told that a scan chose the image and what the source follows.
/// Its answer shows on the source like any other refusal.
#[tokio::test]
async fn a_source_says_why_what_it_follows_is_not_deployed() {
    struct NothingFollowed;

    #[async_trait::async_trait]
    impl temps_core::WorkloadSourceGate for NothingFollowed {
        async fn check(
            &self,
            _: temps_core::WorkloadSourceScope,
            _: &[temps_core::WorkloadSource],
        ) -> Result<temps_core::GateDecision, Box<dyn std::error::Error + Send + Sync>> {
            Ok(temps_core::GateDecision::Allow)
        }

        async fn check_followed_image(
            &self,
            scope: temps_core::WorkloadSourceScope,
            image: &temps_core::FollowedImage,
        ) -> Result<temps_core::GateDecision, Box<dyn std::error::Error + Send + Sync>> {
            assert_eq!(scope.project_id, Some(PROJECT));
            assert_eq!(scope.environment_id, Some(ENVIRONMENT));
            assert!(image.reference.ends_with(&digest('a')), "{image:?}");
            Ok(temps_core::GateDecision::Block {
                reason: format!("Name a digest instead of following {}", image.follows),
            })
        }
    }

    let Some(test) = database().await else { return };
    let h = harness_gated_by(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
        temps_core::WorkloadSources::gated_by(Arc::new(NothingFollowed)),
    );
    let source = saved_source(&h.sources).await;
    let reason = format!(
        "Name a digest instead of following {}/{}:latest",
        source.registry_host, source.repository
    );

    let outcome = h.reconciler.scan(&source).await;
    assert!(
        matches!(&outcome, ScanOutcome::Failed { message } if message.contains(&reason)),
        "{outcome:?}"
    );
    assert!(h.queue.image_jobs().is_empty());
    let stored = reload(&h.db, source.id).await;
    assert_eq!(stored.last_attempted_digest, None);
    assert!(stored
        .last_scan_error
        .is_some_and(|error| error.contains(&reason)));
}

/// A source saved while its project could be deployed stays when the project
/// no longer can. Its scans then fail with that reason whatever the registry
/// answers, also when it answers what was already deployed or nothing that
/// matches: shown as read without trouble, the source would look as if it
/// were still deploying.
#[tokio::test]
async fn a_scan_of_a_project_that_stopped_being_deployable_fails_whatever_the_registry_says() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([
            Ok(Some(resolved("latest", &digest('a')))),
            Ok(Some(resolved("latest", &digest('a')))),
            Ok(None),
        ]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 1);
    assert_eq!(
        reload(&h.db, source.id).await.last_scan_status.as_deref(),
        Some("ok")
    );
    h.db.execute_unprepared(&format!(
        "UPDATE projects SET hosting = 'external' WHERE id = {PROJECT}"
    ))
    .await
    .unwrap();

    for answer in ["the digest that was deployed", "no matching tag"] {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        let outcome = h.reconciler.scan(&claimed).await;
        assert!(
            matches!(&outcome, ScanOutcome::Failed { message } if message.contains("runs outside")),
            "{answer}: {outcome:?}"
        );
        let stored = reload(&h.db, source.id).await;
        assert_eq!(
            stored.last_scan_status.as_deref(),
            Some("failed"),
            "{answer}"
        );
        assert!(
            stored
                .last_scan_error
                .as_deref()
                .is_some_and(|error| error.contains("runs outside")),
            "{answer}: {:?}",
            stored.last_scan_error
        );
    }
    assert_eq!(h.queue.image_jobs().len(), 1, "nothing more was asked for");
}

#[tokio::test]
async fn a_paused_source_is_not_scanned() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let mut paused = follow_tag("ghcr.io/org/app", "latest");
    paused.paused = Some(true);
    h.sources
        .put(PROJECT, ENVIRONMENT, paused, None, Some(USER))
        .await
        .unwrap();

    assert_eq!(h.reconciler.tick().await.unwrap(), 0);

    assert!(h.registry.calls().is_empty());
    assert!(h.queue.image_jobs().is_empty());
}

#[tokio::test]
async fn a_sync_with_redeploy_deploys_the_same_digest_again() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    saved_source(&h.sources).await;
    h.reconciler.tick().await.unwrap();

    let version = shown_version(&h.sources).await;
    h.sources
        .request_sync(PROJECT, ENVIRONMENT, &version, false)
        .await
        .unwrap();
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 1, "a plain sync only scans");

    h.sources
        .request_sync(PROJECT, ENVIRONMENT, &version, true)
        .await
        .unwrap();
    h.reconciler.tick().await.unwrap();
    assert_eq!(h.queue.image_jobs().len(), 2);
}

#[tokio::test]
async fn a_tick_drains_more_sources_than_one_claim_holds() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    let total = CLAIM_BATCH as i32 + 3;
    for index in 0..total {
        let environment = 7400 + index;
        h.db.execute_unprepared(&format!(
            "INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
                 created_at, updated_at) \
             VALUES ({environment}, 'Env {index}', 'env-{index}', 'shop-env-{index}', '', '[]', \
                 {PROJECT}, now(), now())"
        ))
        .await
        .unwrap();
        h.sources
            .put(
                PROJECT,
                environment,
                follow_tag("ghcr.io/org/app", "latest"),
                None,
                Some(USER),
            )
            .await
            .unwrap();
    }

    assert_eq!(h.reconciler.tick().await.unwrap(), total as usize);
    assert_eq!(h.queue.image_jobs().len(), total as usize);
}

#[test]
fn backoff_doubles_from_one_interval_up_to_the_ceiling() {
    assert_eq!(backoff(300, 0), Duration::from_secs(300));
    assert_eq!(backoff(300, 1), Duration::from_secs(600));
    assert_eq!(backoff(300, 3), Duration::from_secs(2400));
    assert_eq!(backoff(300, 10), MAX_BACKOFF);
    assert_eq!(backoff(86_400, 0), MAX_BACKOFF);
    // Values that should never be stored still produce a bounded wait.
    assert_eq!(backoff(300, i32::MAX), MAX_BACKOFF);
    assert_eq!(backoff(300, -4), Duration::from_secs(300));
    assert_eq!(backoff(0, 0), Duration::from_secs(1));
    assert_eq!(backoff(-10, 2), Duration::from_secs(4));
}

/// Two scans of one registry are in flight at once. The first is told to
/// wait fifteen minutes and the other, answered later, one: the longer wait
/// stands, for this process and for the next claim.
#[tokio::test]
async fn a_second_rate_limit_does_not_shorten_a_longer_wait() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Ok(None)]),
        RecordingQueue::new(),
    );
    let first = saved_source(&h.sources).await;
    let second = h
        .sources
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

    for (source, seconds) in [(&first, 900), (&second, 60)] {
        let outcome = h
            .reconciler
            .registry_failed(source, &rate_limited(Some(seconds)))
            .await;
        assert!(matches!(outcome, ScanOutcome::Failed { .. }), "{outcome:?}");
    }

    let left = h.reconciler.waiting("ghcr.io").expect("still waiting");
    assert!(left > Duration::from_secs(880), "{left:?}");
    for source in [&first, &second] {
        let stored = reload(&h.db, source.id).await;
        for at in [
            stored.registry_wait_until.expect("remembered"),
            stored.next_scan_at,
        ] {
            let left = (at - chrono::Utc::now()).num_seconds();
            assert!(left > 880, "{} waits {left} seconds", source.repository);
        }
    }
    assert!(h.sources.claim_due(10).await.unwrap().is_empty());
}

/// The environment is paused, or somebody else's deployment (a rollback, a
/// failover recovery, a manual one) is on its way: the image is found, shown
/// as waiting, looked at again soon, and deployed once nothing is in the way.
#[tokio::test]
async fn an_image_waits_for_a_paused_environment_and_for_other_work() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    let mut daily = follow_tag("ghcr.io/org/app", "latest");
    daily.interval_seconds = Some(86_400);
    let source = h
        .sources
        .put(PROJECT, ENVIRONMENT, daily, None, Some(USER))
        .await
        .unwrap()
        .after;
    environment_runs(&h.db, 9001, "ghcr.io/org/app:manual").await;

    for (what, state, in_the_way) in [
        (
            "a paused environment",
            "UPDATE deployments SET state = 'paused' WHERE id = 9001",
            "9001",
        ),
        (
            "a recovery",
            "UPDATE deployments SET state = 'completed' WHERE id = 9001; \
             INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
                 context_vars, created_at, updated_at) \
             SELECT 9002, project_id, environment_id, 'shop-9002', 'running', '{}'::jsonb, \
                 '{\"trigger\": \"failover_recovery\"}'::jsonb, now(), now() \
             FROM deployments WHERE id = 9001",
            "9002",
        ),
        (
            "a deployment that serves and is not done",
            "UPDATE deployments SET state = 'completed' WHERE id = 9002; \
             UPDATE deployments SET state = 'running' WHERE id = 9001; \
             INSERT INTO deployment_jobs (deployment_id, job_id, job_type, name, status, \
                 log_id, created_at, updated_at) \
             VALUES (9001, 'mark_deployment_complete', 'MarkDeploymentCompleteJob', \
                 'Complete', 2, 'log-9001', now(), now())",
            "9001",
        ),
    ] {
        h.db.execute_unprepared(state).await.unwrap();
        let claimed = claim(&h.sources, &h.db, source.id).await;

        let outcome = h.reconciler.scan(&claimed).await;

        let ScanOutcome::Held { reason } = outcome else {
            panic!("{what}: {outcome:?}");
        };
        assert!(reason.contains(in_the_way), "{what}: {reason}");
        let held = reload(&h.db, source.id).await;
        assert_eq!(held.last_scan_status.as_deref(), Some("held"));
        assert_eq!(held.last_scan_error, Some(reason));
        assert_eq!(held.last_seen_digest, Some(digest('b')));
        assert_eq!(held.last_attempted_digest, None, "{what}: not attempted");
        assert_eq!(held.consecutive_failures, 0);
        let wait = (held.next_scan_at - chrono::Utc::now()).num_seconds();
        assert!((250..=300).contains(&wait), "{what}: next scan in {wait}");
    }
    assert!(h.queue.image_jobs().is_empty());

    // A restart cut it short: it goes on serving as `running` for good, and
    // nothing is on its way.
    h.db.execute_unprepared("UPDATE deployment_jobs SET status = 4 WHERE deployment_id = 9001")
        .await
        .unwrap();
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
    let deployed = reload(&h.db, source.id).await;
    assert_eq!(deployed.last_scan_status.as_deref(), Some("ok"));
    assert_eq!(deployed.last_scan_error, None);
}

/// A source paused by a rollback deploys nothing. Resuming it does not undo
/// the rollback: the image that was rolled back is still the one that was
/// attempted, even when its request had not become a deployment yet. A newer
/// image is deployed.
#[tokio::test]
async fn resuming_after_a_rollback_deploys_the_next_image_and_not_the_old_one() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('b')),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);
    assert_eq!(h.queue.image_jobs().len(), 1);
    let before = shown_version(&h.sources).await;

    h.db.execute_unprepared("UPDATE environments SET protected = true")
        .await
        .unwrap();
    let paused = sources::stop_for_rollback(h.db.as_ref(), PROJECT, ENVIRONMENT)
        .await
        .unwrap();
    assert_eq!(paused, Some(source.id));
    let stored = reload(&h.db, source.id).await;
    assert!(stored.paused);
    assert_eq!(
        stored.pause_reason.as_deref(),
        Some(sources::PAUSED_AFTER_ROLLBACK)
    );
    interval_passes(&h.db).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 0);

    // A form that was open before the rollback cannot resume it by accident,
    // and neither can an edit that does not say so.
    let refused = h
        .sources
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            Some(&before),
            Some(USER),
        )
        .await
        .expect_err("an outdated form");
    assert!(
        matches!(refused, ImageAutomationError::SourceChanged { .. }),
        "{refused}"
    );
    let mut edit = follow_tag("ghcr.io/org/app", "latest");
    edit.paused = None;
    edit.interval_seconds = Some(60);
    let edited = h
        .sources
        .put(PROJECT, ENVIRONMENT, edit, None, Some(USER))
        .await
        .unwrap()
        .after;
    assert!(edited.paused);
    assert_eq!(
        edited.pause_reason.as_deref(),
        Some(sources::PAUSED_AFTER_ROLLBACK)
    );

    let resumed = h
        .sources
        .put(
            PROJECT,
            ENVIRONMENT,
            follow_tag("ghcr.io/org/app", "latest"),
            None,
            Some(USER),
        )
        .await
        .unwrap()
        .after;
    assert!(!resumed.paused);
    assert_eq!(resumed.pause_reason, None);
    // Long after a request counts as lost: it is not sent again either.
    h.db.execute_unprepared(
        "UPDATE environment_image_sources SET last_attempted_at = now() - interval '1 hour'",
    )
    .await
    .unwrap();
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert_eq!(h.reconciler.scan(&claimed).await, ScanOutcome::Unchanged);
    assert_eq!(h.queue.image_jobs().len(), 1);

    h.registry.serve(Ok(Some(resolved("latest", &digest('c')))));
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&claimed).await,
        ScanOutcome::Deployed { .. }
    ));
}

/// A scan was claimed before an environment nobody depends on was rolled
/// back, so its copy of the source still has the attempt the rollback
/// retired. It must not bring that attempt back: a late delivery of its
/// request would be deployed over the rollback.
#[tokio::test]
async fn a_scan_claimed_before_a_rollback_does_not_bring_the_retired_attempt_back() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    h.db.execute_unprepared(&format!(
        "UPDATE environments SET name = 'staging', slug = 'staging' WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let source = saved_source(&h.sources).await;
    environment_runs(&h.db, 9001, "ghcr.io/org/app:manual").await;

    // The request of the first image is queued and has not arrived.
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);
    let requested = reload(&h.db, source.id).await;
    assert!(requested.last_attempt_seq.is_some());
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert_eq!(claimed.last_attempt_seq, requested.last_attempt_seq);

    h.db.execute_unprepared(
        "INSERT INTO deployments (id, project_id, environment_id, slug, state, metadata, \
             created_at, updated_at) \
         SELECT 9002, project_id, environment_id, 'shop-9002', 'running', \
             '{\"is_rollback\": true}'::jsonb, now(), now() FROM deployments WHERE id = 9001",
    )
    .await
    .unwrap();
    let paused = sources::stop_for_rollback(h.db.as_ref(), PROJECT, ENVIRONMENT)
        .await
        .unwrap();
    assert_eq!(paused, None, "nobody depends on this environment");
    let stopped = reload(&h.db, source.id).await;
    assert_eq!(stopped.last_attempt_seq, None);

    // The scan finds another image, which has to wait for the rollback.
    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
    let outcome = h.reconciler.scan(&claimed).await;

    assert_eq!(
        reload(&h.db, source.id).await,
        stopped,
        "the scan ({outcome:?}) changed what the rollback left"
    );
    assert_eq!(outcome, ScanOutcome::Superseded);

    // Later scans are not affected: the newer image waits for the rollback
    // and is deployed after it.
    let next = claim(&h.sources, &h.db, source.id).await;
    let outcome = h.reconciler.scan(&next).await;
    assert!(matches!(outcome, ScanOutcome::Held { .. }), "{outcome:?}");
    let held = reload(&h.db, source.id).await;
    assert_eq!(held.last_attempt_seq, None);
    assert_eq!(held.last_attempted_digest, Some(digest('a')));
    h.db.execute_unprepared("UPDATE deployments SET state = 'completed' WHERE id = 9002")
        .await
        .unwrap();
    let next = claim(&h.sources, &h.db, source.id).await;
    let outcome = h.reconciler.scan(&next).await;
    assert!(
        matches!(outcome, ScanOutcome::Deployed { .. }),
        "{outcome:?}"
    );
    let deployed = reload(&h.db, source.id).await;
    assert_eq!(deployed.last_attempt_seq, Some(next.claim_seq));
    assert!(deployed.last_attempt_seq > requested.last_attempt_seq);
}

/// The other order: the scan had already recorded its own attempt when the
/// environment was rolled back. What it does with that attempt afterwards,
/// whether giving it back, sending it again or noting that it was asked for,
/// finds nothing.
#[tokio::test]
async fn an_attempt_recorded_before_a_rollback_cannot_be_released_or_resent_after_it() {
    let Some(test) = database().await else { return };
    let h = harness(
        test.connection_arc(),
        ScriptedRegistry::serving("latest", &digest('a')),
        RecordingQueue::new(),
    );
    h.db.execute_unprepared(&format!(
        "UPDATE environments SET name = 'staging', slug = 'staging' WHERE id = {ENVIRONMENT}"
    ))
    .await
    .unwrap();
    let source = saved_source(&h.sources).await;
    assert_eq!(h.reconciler.tick().await.unwrap(), 1);
    let claimed = claim(&h.sources, &h.db, source.id).await;
    assert!(claimed.last_attempt_seq.is_some());
    let attempt = h
        .sources
        .mark_attempted(&claimed, &resolved("latest", &digest('b')))
        .await
        .unwrap()
        .expect("a newer image");
    // Read while the attempt was the latest, as a resending scan does.
    let resending = reload(&h.db, source.id).await;
    assert_eq!(resending.last_attempt_seq, Some(attempt));

    sources::stop_for_rollback(h.db.as_ref(), PROJECT, ENVIRONMENT)
        .await
        .unwrap();
    let stopped = reload(&h.db, source.id).await;
    assert_eq!(stopped.last_attempt_seq, None);
    assert_eq!(stopped.last_attempted_digest, Some(digest('b')));

    h.sources.release_attempt(&claimed, attempt).await.unwrap();
    h.sources
        .record_requested(&claimed, attempt, true)
        .await
        .unwrap();
    assert!(!h
        .sources
        .claim_resend(&resending, Duration::ZERO)
        .await
        .unwrap());
    h.sources.release_resend(&resending, attempt).await.unwrap();
    assert_eq!(reload(&h.db, source.id).await, stopped);

    // Nor does a later scan of the same image send anything.
    let sent = h.queue.image_jobs().len();
    h.registry.serve(Ok(Some(resolved("latest", &digest('b')))));
    let next = claim(&h.sources, &h.db, source.id).await;
    assert_eq!(h.reconciler.scan(&next).await, ScanOutcome::Unchanged);
    assert_eq!(h.queue.image_jobs().len(), sent);
}

/// Neither registry's sources can take every slot: two scans of a registry
/// run at once, and another registry is scanned beside them.
#[tokio::test]
async fn at_most_two_scans_of_a_registry_run_at_once() {
    let Some(test) = database().await else { return };
    let db = test.connection_arc();
    let sources = Arc::new(ImageSourceService::new(db.clone()));
    db.execute_unprepared(&format!(
        "INSERT INTO environments(id, name, slug, subdomain, host, upstreams, project_id, \
             created_at, updated_at) \
         SELECT 7000 + n, 'env' || n, 'env' || n, 'env-' || n, '', '[]', {PROJECT}, now(), now() \
         FROM generate_series(1, 6) n; \
         INSERT INTO environment_image_sources(project_id, environment_id, registry_host, \
             repository, policy, tag, next_scan_at) \
         SELECT {PROJECT}, 7000 + n, CASE WHEN n = 6 THEN 'quay.io' ELSE 'ghcr.io' END, \
             'org/app' || n, 'tag', 'latest', now() - n * interval '1 second' \
         FROM generate_series(1, 6) n"
    ))
    .await
    .unwrap();
    let registry = Arc::new(BusyRegistry::default());
    let reconciler = ImageReconciler::new(
        sources,
        registry.clone(),
        Arc::new(AnonymousAccess),
        RecordingQueue::new(),
        RecordingAudit::new(),
        None,
    );

    assert_eq!(reconciler.tick().await.unwrap(), 6);

    let most = registry.most.lock().unwrap().clone();
    assert_eq!(most.get("ghcr.io"), Some(&2));
    assert_eq!(most.get("quay.io"), Some(&1));
    assert_eq!(
        registry.order.lock().unwrap().last().map(String::as_str),
        Some("ghcr.io"),
        "the other registry did not wait for all of them"
    );
}

/// Takes a while to answer and counts the scans of each host meanwhile.
#[derive(Default)]
struct BusyRegistry {
    running: Mutex<HashMap<String, usize>>,
    most: Mutex<HashMap<String, usize>>,
    order: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl ImageRegistry for BusyRegistry {
    async fn resolve(
        &self,
        repository: &ImageRepository,
        _access: &crate::registry::RegistryAccess,
        _policy: &Policy,
    ) -> Result<Option<ResolvedImage>, RegistryError> {
        let host = repository.registry_host.clone();
        {
            let mut running = self.running.lock().unwrap();
            let now = running.entry(host.clone()).or_default();
            *now += 1;
            let mut most = self.most.lock().unwrap();
            let most = most.entry(host.clone()).or_default();
            *most = (*most).max(*now);
            self.order.lock().unwrap().push(host.clone());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Some(now) = self.running.lock().unwrap().get_mut(&host) {
            *now -= 1;
        }
        Ok(None)
    }
}

/// People are told after five failures in a row and then ever less often,
/// about the project and environment it happens in. A notification that
/// cannot be sent changes nothing about the scan.
#[tokio::test]
async fn repeated_failures_are_told_and_not_every_time() {
    let Some(test) = database().await else { return };
    let mut h = harness(
        test.connection_arc(),
        ScriptedRegistry::new([Err(RegistryError::NotFound {
            host: "ghcr.io".to_string(),
            repository: "org/app".to_string(),
            reference: "latest".to_string(),
        })]),
        RecordingQueue::new(),
    );
    let source = saved_source(&h.sources).await;
    for failures in 1..=11 {
        let claimed = claim(&h.sources, &h.db, source.id).await;
        h.reconciler.scan(&claimed).await;
        let told = match failures {
            ..=4 => 0,
            5..=9 => 1,
            _ => 2,
        };
        assert_eq!(h.notifications.sent().len(), told, "after {failures}");
    }
    let first = &h.notifications.sent()[0];
    assert_eq!(first.project_id, Some(PROJECT));
    assert_eq!(first.environment_id, Some(ENVIRONMENT));
    assert_eq!(first.source, Some(NotificationSource::Deployment));
    assert!(first.message.contains("ghcr.io/org/app"), "{first:?}");
    assert!(first.message.contains("last 5 scans"), "{first:?}");
    // Otherwise the tenth failure, or an outage a day later, reaches nobody.
    assert!(h
        .notifications
        .sent()
        .iter()
        .all(|sent| sent.bypass_throttling));

    // A success starts the count again.
    h.registry.serve(Ok(None));
    let claimed = claim(&h.sources, &h.db, source.id).await;
    h.reconciler.scan(&claimed).await;
    assert_eq!(reload(&h.db, source.id).await.consecutive_failures, 0);

    let refusing = Arc::new(RecordingNotifications::failing());
    h.reconciler = Arc::new(ImageReconciler::new(
        h.sources.clone(),
        ScriptedRegistry::new([Err(rate_limited(None))]),
        Arc::new(AnonymousAccess),
        h.queue.clone(),
        h.audit.clone(),
        Some(refusing.clone()),
    ));
    h.db.execute_unprepared("UPDATE environment_image_sources SET consecutive_failures = 4")
        .await
        .unwrap();
    let source = reload(&h.db, source.id).await;
    assert!(matches!(
        h.reconciler.scan(&source).await,
        ScanOutcome::Failed { .. }
    ));
    assert_eq!(refusing.sent().len(), 1);
    // Another fifth failure, days later, is another notice: a provider that
    // drops repeated IDs must not drop it.
    assert_ne!(refusing.sent()[0].id, first.id);
    assert_eq!(reload(&h.db, source.id).await.consecutive_failures, 5);
}

#[test]
fn people_are_told_ever_less_often() {
    let told: Vec<i32> = (-1..=170).filter(|count| tells_people(*count)).collect();
    assert_eq!(told, vec![5, 10, 20, 40, 80, 160]);
}
