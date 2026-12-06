// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An experiment's life against a migrated PostgreSQL: define, start,
//! record exposures, read results, stop automatically on a breach, and
//! complete at the planned end.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use sea_orm::{ActiveModelTrait, DatabaseConnection, Set};
use temps_analytics_funnels::goals::{AnalyticsGoalInput, AnalyticsGoalKind, AnalyticsGoalService};
use temps_analytics_funnels::services::FunnelService;
use temps_core::flag_exposure::{FlagExposure, FlagExposureSink};
use temps_core::notifications::{
    EmailMessage, NotificationData, NotificationError, NotificationService,
};
use temps_core::NoopAuditLogger;
use temps_entities::{error_events, error_groups, events};
use temps_flags::services::flag_service::{parse_rules, CreateFlag, SetRules};
use temps_flags::{FlagRule, FlagService, FlagValueType, FlagVariant, RuleServe, VariantWeight};
use tokio::sync::mpsc;

use super::exposure::{write_batch, ExposureRecorder, ExposureRow};
use super::safety::SafetyChecker;
use super::service::ExperimentService;
use super::types::*;
use crate::common::StorageProfile;
use crate::persons::db_tests::{create_project, create_visitor, test_db};

#[derive(Default)]
struct Notifications(Mutex<Vec<String>>);

#[async_trait]
impl NotificationService for Notifications {
    async fn send_email(&self, _message: EmailMessage) -> Result<(), NotificationError> {
        Ok(())
    }

    async fn send_notification(
        &self,
        notification: NotificationData,
    ) -> Result<(), NotificationError> {
        self.0.lock().unwrap().push(notification.title);
        Ok(())
    }

    async fn is_configured(&self) -> Result<bool, NotificationError> {
        Ok(true)
    }
}

/// Move what the recorder queued into the table, as the writer would.
async fn drain(db: &DatabaseConnection, receiver: &mut mpsc::Receiver<ExposureRow>) -> u64 {
    let mut batch = Vec::new();
    while let Ok(row) = receiver.try_recv() {
        batch.push(row);
    }
    write_batch(db, &batch).await.expect("write exposures")
}

#[tokio::test]
async fn an_experiment_runs_reports_and_stops_itself_on_a_breach() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, environment_id) = create_project(db.as_ref(), "experiment").await;
    let flags = Arc::new(FlagService::new(db.clone()));
    let goals = Arc::new(AnalyticsGoalService::new(db.clone()));
    let variant = |key: &str| FlagVariant {
        key: key.into(),
        value: serde_json::json!(key),
        description: None,
    };
    flags
        .create(
            project_id,
            CreateFlag {
                key: "checkout-button".into(),
                value_type: FlagValueType::String,
                default_value: serde_json::json!("control"),
                description: None,
                client_visible: true,
                variants: vec![variant("control"), variant("test")],
                exposure_sample_rate: 0.1,
            },
        )
        .await
        .expect("flag");
    let split = vec![FlagRule {
        description: None,
        conditions: vec![],
        rollout_percentage: None,
        serve: RuleServe::Split {
            split: vec![
                VariantWeight {
                    variant: "control".into(),
                    weight: 50,
                },
                VariantWeight {
                    variant: "test".into(),
                    weight: 50,
                },
            ],
        },
    }];
    flags
        .set_rules(
            project_id,
            "checkout-button",
            environment_id,
            SetRules {
                rules: split.clone(),
                expected_updated_at: None,
            },
        )
        .await
        .expect("rules");
    let signup = goals
        .create(
            project_id,
            AnalyticsGoalInput {
                name: "Signup".into(),
                kind: AnalyticsGoalKind::Event,
                event_name: Some("signup".into()),
                event_filter: vec![],
                page_path: None,
                revenue_property: None,
                revenue_currency: None,
            },
        )
        .await
        .expect("goal")
        .id;

    let (recorder, mut receiver) = ExposureRecorder::new();
    let recorder = Arc::new(recorder);
    let service = Arc::new(ExperimentService::new(
        db.clone(),
        flags.clone(),
        goals.clone(),
        Arc::new(FunnelService::new(db.clone())),
        recorder.clone(),
        StorageProfile::postgres_only(),
    ));
    let now = Utc::now();
    let request = || CreateExperimentRequest {
        name: "Checkout button".into(),
        hypothesis: Some("A green button converts more".into()),
        flag_key: "checkout-button".into(),
        control_variant: "control".into(),
        variants: None,
        primary_goal_id: Some(signup),
        primary_funnel_id: None,
        secondary_goal_ids: None,
        exposure_sample_rate: Some(0.5),
        planned_days: Some(7),
    };
    let draft = service
        .create(project_id, request(), None, now - Duration::hours(3))
        .await
        .expect("create");
    assert_eq!(draft.status, ExperimentStatus::Draft);
    assert_eq!(draft.variants, vec!["control", "test"]);

    // Starting raises the flag's rate and registers it with the recorder.
    let started = service
        .start(project_id, draft.id, now - Duration::hours(2))
        .await
        .expect("start");
    assert_eq!(started.status, ExperimentStatus::Running);
    assert_eq!(started.previous_exposure_sample_rate, Some(0.1));
    let flag = flags.get(project_id, "checkout-button").await.unwrap().flag;
    assert_eq!(flag.exposure_sample_rate, 0.5);
    let error = service
        .start(project_id, draft.id, now)
        .await
        .expect_err("already running");
    assert!(error.to_string().contains("only a draft"), "{error}");

    // Twelve visitors per side. Control visitors convert; test visitors
    // hit an error and do not.
    let group = error_groups::ActiveModel {
        title: Set("TypeError: button is undefined".into()),
        error_type: Set("TypeError".into()),
        first_seen: Set(now),
        last_seen: Set(now),
        total_count: Set(12),
        status: Set("unresolved".into()),
        ignore_user_count: Set(0),
        ignore_forever: Set(false),
        resolved_in_next_release: Set(false),
        issue_type: Set("error".into()),
        project_id: Set(project_id),
        created_at: Set(now),
        updated_at: Set(now),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .expect("group");
    for index in 0..24 {
        let side = if index % 2 == 0 { "control" } else { "test" };
        let visitor = create_visitor(
            db.as_ref(),
            project_id,
            environment_id,
            &format!("x{index}"),
            None,
            None,
            1,
        )
        .await;
        let exposed_at = now - Duration::minutes(90);
        recorder.offer(FlagExposure {
            project_id,
            visitor_id: visitor,
            flag_key: "checkout-button",
            variant: side,
            at: exposed_at,
        });
        // A later exposure to the other variant does not move the visitor.
        recorder.offer(FlagExposure {
            project_id,
            visitor_id: visitor,
            flag_key: "checkout-button",
            variant: if side == "control" { "test" } else { "control" },
            at: exposed_at + Duration::minutes(5),
        });
        if side == "control" {
            events::ActiveModel {
                project_id: Set(project_id),
                environment_id: Set(Some(environment_id)),
                session_id: Set(Some(format!("s{index}"))),
                visitor_id: Set(Some(visitor)),
                event_type: Set("custom".into()),
                event_name: Set(Some("signup".into())),
                pathname: Set("/".into()),
                page_path: Set("/".into()),
                hostname: Set("site.example".into()),
                href: Set("https://site.example/".into()),
                timestamp: Set(now - Duration::minutes(60)),
                is_crawler: Set(false),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("conversion");
        } else {
            error_events::ActiveModel {
                error_group_id: Set(group.id),
                project_id: Set(project_id),
                visitor_id: Set(Some(visitor)),
                fingerprint_hash: Set("fp".into()),
                source: Set(Some("custom".into())),
                timestamp: Set(now - Duration::minutes(60)),
                exception_type: Set("TypeError".into()),
                created_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("error event");
        }
    }
    assert_eq!(drain(db.as_ref(), &mut receiver).await, 24);

    let results = service
        .results(project_id, draft.id, now)
        .await
        .expect("results");
    assert_eq!(results.exposed_total, 24);
    let primary = &results.metrics[0];
    assert!(primary.primary && primary.goal_id == Some(signup));
    let control = &primary.variants[0];
    assert_eq!(
        (control.variant.as_str(), control.exposed, control.converted),
        ("control", 12, 12)
    );
    assert_eq!(
        (primary.variants[1].exposed, primary.variants[1].converted),
        (12, 0)
    );
    assert!(control.probability_best > 0.99);
    assert!(!primary.enough_data, "100 exposed per variant are needed");
    let error_check = results
        .safety
        .iter()
        .find(|c| c.check == "error_rate")
        .expect("error check");
    assert_eq!(error_check.variant_value, Some(1.0));
    assert!(
        !error_check.enough_data,
        "the default minimum is 100 exposed"
    );
    assert!(results.unavailable.iter().any(|u| u.section == "ai_cost"));

    // Without automatic stop, the checker notifies once.
    let notifications = Arc::new(Notifications::default());
    let checker = SafetyChecker::new(
        service.clone(),
        notifications.clone(),
        Arc::new(NoopAuditLogger),
    );
    service
        .update_safety_settings(
            project_id,
            UpdateExperimentSafetySettingsRequest {
                min_exposed_per_variant: Some(10),
                ..Default::default()
            },
            None,
            now,
        )
        .await
        .expect("settings");
    let outcome = checker.tick(now).await.expect("tick");
    assert_eq!(outcome.notified, vec![draft.id]);
    assert!(checker.tick(now).await.expect("tick").notified.is_empty());
    assert_eq!(notifications.0.lock().unwrap().len(), 1);

    // With it, the next tick stops the experiment and serves the control.
    let (_, after) = service
        .update_safety_settings(
            project_id,
            UpdateExperimentSafetySettingsRequest {
                auto_stop: Some(true),
                ..Default::default()
            },
            None,
            now,
        )
        .await
        .expect("settings");
    assert!(after.auto_stop && !after.is_default && after.min_exposed_per_variant == 10);
    let outcome = checker.tick(now).await.expect("tick");
    assert_eq!(outcome.stopped, vec![draft.id]);
    let stopped = service.get(project_id, draft.id).await.unwrap();
    assert_eq!(stopped.status, ExperimentStatus::Stopped);
    assert!(stopped
        .stop_reason
        .unwrap()
        .starts_with("Automatic stop: error_rate"));
    assert_eq!(stopped.replaced_rules.len(), 1);
    assert_eq!(stopped.replaced_rules[0].rules, split);
    let flag = flags.get(project_id, "checkout-button").await.unwrap();
    assert_eq!(flag.flag.exposure_sample_rate, 0.1, "rate restored");
    let environment = &flag.environments[0];
    assert_eq!(parse_rules(environment), Some(vec![]));
    assert_eq!(environment.value, Some(serde_json::json!("control")));
    assert!(recorder.dropped() == 0);

    // A second experiment on the free flag completes at its planned end.
    let second = service
        .create(project_id, request(), None, now)
        .await
        .expect("second");
    service
        .start(project_id, second.id, now - Duration::days(8))
        .await
        .expect("start second");
    let outcome = checker.tick(now).await.expect("tick");
    assert_eq!(outcome.completed, vec![second.id]);
    let error = service
        .end(
            project_id,
            second.id,
            ExperimentStatus::Stopped,
            Some("x".into()),
            false,
            now,
        )
        .await
        .expect_err("not running");
    assert!(error.to_string().contains("only a running"), "{error}");

    // Exposures after the stop are ignored; a stopped experiment deletes.
    recorder.offer(FlagExposure {
        project_id,
        visitor_id: 1,
        flag_key: "checkout-button",
        variant: "control",
        at: now,
    });
    assert!(receiver.try_recv().is_err());
    let deleted = service.delete(project_id, draft.id).await.expect("delete");
    assert_eq!(deleted.id, draft.id);
    let error = service.get(project_id, draft.id).await.expect_err("gone");
    assert!(error
        .to_string()
        .contains(&format!("Experiment {} not found", draft.id)));
}

#[tokio::test]
async fn a_definition_must_name_what_the_project_has() {
    let Some(test_db) = test_db().await else {
        return;
    };
    let db: Arc<DatabaseConnection> = test_db.connection_arc();
    let (project_id, _) = create_project(db.as_ref(), "experiment-refusals").await;
    let flags = Arc::new(FlagService::new(db.clone()));
    flags
        .create(
            project_id,
            CreateFlag {
                key: "plain".into(),
                value_type: FlagValueType::Bool,
                default_value: serde_json::json!(false),
                description: None,
                client_visible: true,
                variants: vec![],
                exposure_sample_rate: 0.0,
            },
        )
        .await
        .expect("flag");
    let service = ExperimentService::new(
        db.clone(),
        flags,
        Arc::new(AnalyticsGoalService::new(db.clone())),
        Arc::new(FunnelService::new(db.clone())),
        Arc::new(ExposureRecorder::new().0),
        StorageProfile::postgres_only(),
    );
    let request = |flag_key: &str| CreateExperimentRequest {
        name: "x".into(),
        hypothesis: None,
        flag_key: flag_key.into(),
        control_variant: "control".into(),
        variants: None,
        primary_goal_id: Some(999_999),
        primary_funnel_id: None,
        secondary_goal_ids: None,
        exposure_sample_rate: None,
        planned_days: None,
    };
    let missing = service
        .create(project_id, request("absent"), None, Utc::now())
        .await
        .expect_err("no flag");
    assert!(
        missing.to_string().contains("Flag absent not found"),
        "{missing}"
    );
    let no_variants = service
        .create(project_id, request("plain"), None, Utc::now())
        .await
        .expect_err("no variants");
    assert!(
        no_variants.to_string().contains("add variants to the flag"),
        "{no_variants}"
    );
    let settings = service.safety_settings(project_id).await.expect("defaults");
    assert!(settings.is_default);
    let error = service
        .safety_settings(project_id + 10_000)
        .await
        .expect_err("no project");
    assert_eq!(
        error.to_string(),
        format!("Project {} not found", project_id + 10_000)
    );
}
