// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Setup orchestration against a fake AWS and a real (Docker) database.

use std::sync::Arc;

use super::*;
use crate::aws::S3ActionSummary;
use crate::services::test_support::{
    database, fixture, fixture_for_domain, FakeAws, FakeFactory, FakeMx,
};
use sea_orm::{ConnectionTrait, PaginatorTrait};

const WEBHOOK: &str = "https://temps.example.com/api/t/webhook/ses-inbound";

/// AWS calls that change something.
const MUTATING: &[&str] = &[
    "ses:CreateReceiptRuleSet",
    "ses:SetActiveReceiptRuleSet",
    "ses:CreateReceiptRule",
    "ses:DeleteReceiptRule",
    "s3:CreateBucket",
    "s3:PutBucketPolicy",
    "s3:PutLifecycleConfiguration",
    "sns:CreateTopic",
    "sns:SetTopicAttributes",
    "sns:Subscribe",
];

fn mutations(aws: &FakeAws) -> Vec<String> {
    aws.calls()
        .into_iter()
        .filter(|c| MUTATING.contains(&c.as_str()))
        .collect()
}

fn service(
    db: &Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: &FakeAws,
    mx: Arc<FakeMx>,
) -> SetupService {
    SetupService::new(
        db.clone(),
        provider_service,
        Arc::new(FakeFactory(aws.clone())),
        mx,
    )
}

#[tokio::test]
async fn plan_reads_only_and_lists_every_change() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();

    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.rule_set,
        RuleSetPlan::CreateAndActivate {
            name: TEMPS_RULE_SET.into()
        }
    );
    assert_eq!(
        plan.bucket.as_deref(),
        Some(
            ResourceNames::bucket(
                "123456789012",
                "us-east-1",
                fx.email_domain.id,
                "in.example.com"
            )
            .as_str()
        )
    );
    let resources: Vec<&str> = plan.changes.iter().map(|c| c.resource.as_str()).collect();
    assert_eq!(
        resources,
        [
            "SNS topic",
            "S3 bucket",
            "Receipt rule set",
            "Receipt rule",
            "DNS record (you add it)"
        ]
    );
    assert_eq!(plan.mx_host, "inbound-smtp.us-east-1.amazonaws.com");
    assert!(
        mutations(&aws).is_empty(),
        "plan changed AWS: {:?}",
        aws.calls()
    );
}

#[tokio::test]
async fn apply_without_an_active_rule_set_creates_and_activates_temps_set() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let outcome = setup
        .apply(fx.email_domain.id, Some(14), WEBHOOK)
        .await
        .unwrap();
    let row = outcome.domain;
    assert_eq!(row.status, status::ACTIVE);
    assert!(row.rule_set_owned_by_temps);
    assert_eq!(row.rule_set_name.as_deref(), Some(TEMPS_RULE_SET));
    assert_eq!(row.retention_days, 14);
    assert!(outcome.manual_rule.is_none());
    let topic = row.topic_arn.clone().unwrap();
    let bucket = row.bucket.clone().unwrap();

    {
        let state = aws.state.lock().unwrap();
        assert_eq!(state.active.as_deref(), Some(TEMPS_RULE_SET));
        let rules = &state.rule_sets[TEMPS_RULE_SET];
        assert!(rules
            .iter()
            .any(|r| rule_matches(r, "in.example.com", &bucket, &topic)));
        let (policy, expiration) = &state.buckets[&bucket];
        assert!(policy.as_deref().unwrap().contains("ses.amazonaws.com"));
        assert!(policy.as_deref().unwrap().contains("123456789012"));
        assert_eq!(*expiration, Some(14));
        assert!(state
            .subscriptions
            .iter()
            .any(|(t, e, _)| t == &topic && e == WEBHOOK));
    }
    // The topic is stored before subscribing, so the confirmation is accepted.
    let calls = aws.calls();
    let subscribe = calls.iter().position(|c| c == "sns:Subscribe").unwrap();
    let topic_created = calls.iter().position(|c| c == "sns:CreateTopic").unwrap();
    assert!(topic_created < subscribe);

    // Idempotent: a second run keeps the same resources and row.
    let again = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(again.domain.id, row.id);
    assert_eq!(again.domain.topic_arn.as_deref(), Some(topic.as_str()));
    assert_eq!(again.domain.retention_days, 14);
    assert_eq!(aws.state.lock().unwrap().rule_sets[TEMPS_RULE_SET].len(), 1);
}

#[tokio::test]
async fn a_users_active_rule_set_is_never_modified() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::with_user_rule_set("company-mail");
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert!(matches!(
        &plan.rule_set,
        RuleSetPlan::UserOwned { name, rule_present: false, rules } if name == "company-mail" && rules.len() == 1
    ));
    assert!(plan.warnings.iter().any(|w| w.contains("company-mail")));

    let outcome = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(outcome.domain.status, status::AWAITING_RULE);
    assert!(!outcome.domain.rule_set_owned_by_temps);
    let manual = outcome
        .manual_rule
        .clone()
        .expect("instructions for the user");
    assert_eq!(manual.rule_set_name, "company-mail");
    assert!(manual.cli_command.contains("--rule-set-name company-mail"));
    assert!(manual
        .cli_command
        .contains(outcome.domain.topic_arn.as_deref().unwrap()));
    assert_eq!(
        SetupService::manual_rule_for(&outcome.domain),
        Some(manual.clone())
    );

    let calls = aws.calls();
    for forbidden in [
        "ses:CreateReceiptRuleSet",
        "ses:SetActiveReceiptRuleSet",
        "ses:CreateReceiptRule",
        "ses:DeleteReceiptRule",
    ] {
        assert!(
            !calls.iter().any(|c| c == forbidden),
            "{forbidden} was called"
        );
    }
    assert_eq!(aws.state.lock().unwrap().rule_sets["company-mail"].len(), 1);

    // The user adds the rule; "Check again" completes setup.
    aws.state
        .lock()
        .unwrap()
        .rule_sets
        .get_mut("company-mail")
        .unwrap()
        .push(crate::aws::ReceiptRuleSummary {
            name: manual.rule_name.clone(),
            enabled: true,
            recipients: vec!["in.example.com".into()],
            s3_actions: vec![crate::aws::S3ActionSummary {
                bucket: manual.bucket.clone(),
                object_key_prefix: Some(manual.object_key_prefix.clone()),
                topic_arn: Some(manual.topic_arn.clone()),
            }],
            action_kinds: vec!["S3".into()],
        });
    let done = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(done.domain.status, status::ACTIVE);
    assert!(!done.domain.rule_set_owned_by_temps);
    assert!(done.manual_rule.is_none());

    // Deleting leaves the user's rule set alone and says what to remove.
    let left = setup.delete(done.domain.id).await.unwrap();
    assert!(left
        .iter()
        .any(|l| l.contains("company-mail") && l.contains("remove it yourself")));
    assert!(!aws.calls().iter().any(|c| c == "ses:DeleteReceiptRule"));
}

#[tokio::test]
async fn blockers_stop_apply_before_any_aws_change() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let mx = Arc::new(FakeMx::default());
    mx.set("in.example.com", &["mx.mail-host.example.net"]);
    let setup = service(&db, fx.provider_service.clone(), &aws, mx);

    let error = setup
        .apply(
            fx.email_domain.id,
            None,
            "http://10.0.0.5:8080/api/t/webhook/ses-inbound",
        )
        .await
        .unwrap_err();
    let message = error.to_string();
    assert!(matches!(error, InboundError::Precondition { .. }));
    assert!(
        message.contains("AWS SNS delivers received mail only to HTTPS"),
        "{message}"
    );
    assert!(
        message.contains("already receives mail at mx.mail-host.example.net"),
        "{message}"
    );
    assert!(message.contains("in.in.example.com"), "{message}");
    assert!(mutations(&aws).is_empty(), "{:?}", aws.calls());
    assert!(setup.list().await.unwrap().is_empty());
}

#[tokio::test]
async fn unverified_domains_and_non_receiving_regions_are_blockers() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let mut domain = fx.email_domain.clone().into_active_model();
    domain.status = Set("pending".into());
    domain.update(db.as_ref()).await.unwrap();
    let aws = FakeAws::default();
    aws.state.lock().unwrap().active_error = Some(crate::aws::AwsCallError::new(
        "ses:DescribeActiveReceiptRuleSet",
        Some("InvalidAction"),
        "not available in this region",
    ));
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert_eq!(plan.rule_set, RuleSetPlan::Unknown);
    assert!(plan
        .blockers
        .iter()
        .any(|b| b.contains("is not verified yet")));
    assert!(plan
        .blockers
        .iter()
        .any(|b| b.contains("region us-east-1 did not answer receipt-rule calls")));
}

#[tokio::test]
async fn access_denied_names_the_permission_and_is_recorded_on_the_row() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().deny = Some("s3:CreateBucket");
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        InboundError::Aws {
            access_denied: true,
            step: "create the S3 bucket",
            ..
        }
    ));
    assert!(error
        .to_string()
        .contains("Grant the IAM action s3:CreateBucket"));

    let row = setup.list().await.unwrap().pop().unwrap();
    assert_eq!(row.status, status::PENDING);
    assert!(row.last_error.unwrap().contains("s3:CreateBucket"));
    // The topic step ran and was persisted before the failure.
    assert!(row.topic_arn.is_some());
    assert!(row.bucket.is_none());

    // Fixing the permission and retrying completes.
    aws.state.lock().unwrap().deny = None;
    let done = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(done.domain.status, status::ACTIVE);
    assert!(done.domain.last_error.is_none());
}

#[tokio::test]
async fn deleting_a_temps_owned_domain_removes_only_its_rule() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;

    let left = setup.delete(row.id).await.unwrap();
    assert!(aws.state.lock().unwrap().rule_sets[TEMPS_RULE_SET].is_empty());
    assert!(left.iter().any(|l| l.starts_with("S3 bucket")));
    assert!(left.iter().any(|l| l.starts_with("SNS topic")));
    assert!(matches!(
        setup.get(row.id).await,
        Err(InboundError::DomainNotFound { id }) if id == row.id
    ));
}

#[tokio::test]
async fn unknown_email_domain_is_not_found_with_its_id() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let error = setup.plan(999_999, WEBHOOK).await.unwrap_err();
    assert!(matches!(
        error,
        InboundError::EmailDomainNotFound { domain_id: 999_999 }
    ));
    let error = setup
        .apply(fx.email_domain.id, Some(0), WEBHOOK)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        InboundError::Validation {
            field: "retention_days",
            ..
        }
    ));
}

fn rule(action_kinds: &[&str], bucket: &str, topic: &str) -> ReceiptRuleSummary {
    ReceiptRuleSummary {
        name: "r".into(),
        enabled: true,
        recipients: vec!["in.example.com".into()],
        s3_actions: action_kinds
            .iter()
            .filter(|k| **k == "S3")
            .map(|_| S3ActionSummary {
                bucket: bucket.into(),
                object_key_prefix: None,
                topic_arn: Some(topic.into()),
            })
            .collect(),
        action_kinds: action_kinds.iter().map(|k| k.to_string()).collect(),
    }
}

#[test]
fn a_rule_that_stops_before_storing_does_not_deliver() {
    let (bucket, topic) = ("b", "arn:aws:sns:us-east-1:1:t");
    assert!(rule_matches(
        &rule(&["S3"], bucket, topic),
        "in.example.com",
        bucket,
        topic
    ));
    assert!(rule_matches(
        &rule(&["Lambda", "S3", "Stop"], bucket, topic),
        "in.example.com",
        bucket,
        topic
    ));
    assert!(!rule_matches(
        &rule(&["Stop", "S3"], bucket, topic),
        "in.example.com",
        bucket,
        topic
    ));
    assert!(!rule_matches(
        &rule(&["Bounce", "Stop", "S3"], bucket, topic),
        "in.example.com",
        bucket,
        topic
    ));
    // The S3 action that matters is the one storing in Temps' bucket.
    let mut two = rule(&["S3", "Stop", "S3"], "someone-elses-bucket", topic);
    two.s3_actions[1].bucket = bucket.into();
    assert!(!rule_matches(&two, "in.example.com", bucket, topic));
}

#[test]
fn the_iam_policy_scopes_s3_and_sns_to_temps_resources() {
    let policy: serde_json::Value = serde_json::from_str(IAM_POLICY).unwrap();
    for statement in policy["Statement"].as_array().unwrap() {
        let actions: Vec<&str> = statement["Action"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap())
            .collect();
        let resource = statement["Resource"].as_str().unwrap();
        if resource == "*" {
            assert!(
                actions.iter().all(|a| a.starts_with("ses:")),
                "only SES actions may use every resource: {actions:?}"
            );
        } else if actions.iter().any(|a| a.starts_with("s3:")) {
            assert!(
                resource.starts_with("arn:aws:s3:::temps-inbound-"),
                "{resource}"
            );
        } else {
            assert!(resource.contains(":temps-email-inbound-"), "{resource}");
        }
    }
    // Every SES call setup makes is allowed.
    for action in [
        "ses:DescribeActiveReceiptRuleSet",
        "ses:DescribeReceiptRuleSet",
        "ses:CreateReceiptRuleSet",
        "ses:SetActiveReceiptRuleSet",
        "ses:CreateReceiptRule",
        // Setup run again looks the rule up and updates it in place.
        "ses:DescribeReceiptRule",
        "ses:UpdateReceiptRule",
        "ses:DeleteReceiptRule",
    ] {
        assert!(IAM_POLICY.contains(action), "{action} is missing");
    }
    // Every bucket and topic setup creates is inside those patterns.
    let names = ResourceNames::for_domain(7, "in.example.com");
    assert!(names.topic.starts_with("temps-email-inbound-"));
    assert!(
        ResourceNames::bucket("1", "us-east-1", 7, "in.example.com").starts_with("temps-inbound-")
    );
}

#[tokio::test]
async fn a_rule_set_named_like_temps_but_not_created_by_it_is_the_users() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();

    // Active: treated like any user set, never written to.
    let fx = fixture(&db, None).await;
    let aws = FakeAws::with_user_rule_set(TEMPS_RULE_SET);
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert!(
        matches!(&plan.rule_set, RuleSetPlan::UserOwned { name, .. } if name == TEMPS_RULE_SET)
    );
    let outcome = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(outcome.domain.status, status::AWAITING_RULE);
    assert!(!outcome.domain.rule_set_owned_by_temps);
    assert!(!aws.calls().iter().any(|c| c == "ses:CreateReceiptRule"));
    assert_eq!(outcome.manual_rule.unwrap().rule_set_name, TEMPS_RULE_SET);

    // Inactive: never activated or changed; setup explains instead.
    let fx = fixture_for_domain(&db, None, "in2.example.com").await;
    let aws = FakeAws::default();
    aws.state
        .lock()
        .unwrap()
        .rule_sets
        .insert(TEMPS_RULE_SET.to_string(), Vec::new());
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not create")),
        "{error}"
    );
    let calls = aws.calls();
    assert!(
        !calls.iter().any(|c| c == "ses:CreateReceiptRule"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == "ses:SetActiveReceiptRuleSet"),
        "{calls:?}"
    );
}

#[tokio::test]
async fn ownership_of_temps_set_is_recorded_and_outlives_its_domains() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let aws = FakeAws::default();
    let fx = fixture(&db, None).await;
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let first = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    assert!(first.rule_set_owned_by_temps);
    setup.delete(first.id).await.unwrap();

    // Same account and region, another domain: Temps' set is still Temps'.
    let other = fixture_for_domain(&db, None, "in2.example.com").await;
    let setup = service(
        &db,
        other.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let plan = setup.plan(other.email_domain.id, WEBHOOK).await.unwrap();
    assert_eq!(
        plan.rule_set,
        RuleSetPlan::AddToTempsSet {
            name: TEMPS_RULE_SET.into()
        }
    );
    let second = setup
        .apply(other.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(second.domain.status, status::ACTIVE);
    assert!(second.domain.rule_set_owned_by_temps);
}

#[tokio::test]
async fn a_set_the_user_activates_during_setup_is_never_displaced() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().activate_during_put_rule = Some("company-mail".into());
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let outcome = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();

    assert!(!aws
        .calls()
        .iter()
        .any(|c| c == "ses:SetActiveReceiptRuleSet"));
    assert_eq!(
        aws.state.lock().unwrap().active.as_deref(),
        Some("company-mail")
    );
    assert_eq!(outcome.domain.status, status::AWAITING_RULE);
    assert!(!outcome.domain.rule_set_owned_by_temps);
    assert_eq!(outcome.manual_rule.unwrap().rule_set_name, "company-mail");
}

#[tokio::test]
async fn retention_is_recorded_only_once_s3_has_it() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, Some(30), WEBHOOK)
        .await
        .unwrap()
        .domain;
    let bucket = row.bucket.clone().unwrap();

    aws.state.lock().unwrap().deny = Some("s3:PutLifecycleConfiguration");
    // Apply with a shorter retention fails at S3: the row keeps 30, so
    // cleanup never deletes mail S3 still keeps.
    setup
        .apply(fx.email_domain.id, Some(1), WEBHOOK)
        .await
        .unwrap_err();
    assert_eq!(setup.get(row.id).await.unwrap().retention_days, 30);
    setup.set_retention(row.id, 7).await.unwrap_err();
    assert_eq!(setup.get(row.id).await.unwrap().retention_days, 30);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(30));

    aws.state.lock().unwrap().deny = None;
    let updated = setup.set_retention(row.id, 7).await.unwrap();
    assert_eq!(updated.retention_days, 7);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(7));
    // A retry of setup without a value keeps the applied retention.
    let again = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    assert_eq!(again.retention_days, 7);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(7));
}

#[tokio::test]
async fn a_domain_stays_bound_to_the_region_it_was_set_up_in() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    assert_eq!(row.region, "us-east-1");

    // The provider moves to another region.
    let provider = email_providers::Entity::find_by_id(row.provider_id)
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    let mut active = provider.into_active_model();
    active.region = Set("us-west-2".into());
    active.update(db.as_ref()).await.unwrap();

    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.contains("us-east-1") && b.contains("us-west-2")),
        "{:?}",
        plan.blockers
    );
    assert!(matches!(
        setup.apply(fx.email_domain.id, None, WEBHOOK).await,
        Err(InboundError::Precondition { .. })
    ));
    assert_eq!(setup.get(row.id).await.unwrap().region, "us-east-1");

    // Stopping and retention changes still reach the original region.
    aws.state.lock().unwrap().regions.clear();
    setup.set_retention(row.id, 9).await.unwrap();
    setup.delete(row.id).await.unwrap();
    let regions = aws.state.lock().unwrap().regions.clone();
    assert!(!regions.is_empty());
    assert!(regions.iter().all(|r| r == "us-east-1"), "{regions:?}");
    assert!(aws.state.lock().unwrap().rule_sets[TEMPS_RULE_SET].is_empty());
}

#[test]
fn a_stop_in_an_earlier_rule_keeps_mail_from_temps_rule() {
    let (bucket, topic) = ("b", "arn:aws:sns:us-east-1:1:t");
    let domain = "in.example.com";
    let stop = |name: &str, recipients: &[&str]| ReceiptRuleSummary {
        name: name.into(),
        enabled: true,
        recipients: recipients.iter().map(|r| r.to_string()).collect(),
        s3_actions: vec![],
        action_kinds: vec!["Lambda".into(), "Stop".into()],
    };
    let temps = ReceiptRuleSummary {
        name: "temps-inbound-1-abcd".into(),
        ..rule(&["S3"], bucket, topic)
    };
    let reach = |rules: Vec<ReceiptRuleSummary>| rule_reach(&rules, domain, bucket, topic);

    assert_eq!(
        reach(vec![temps.clone()]),
        RuleReach::Stored {
            rule: temps.name.clone()
        }
    );
    // Every recipient, the domain itself, or a parent-domain entry: blocked.
    for recipients in [&[][..], &["IN.example.com"][..], &[".example.com"][..]] {
        assert_eq!(
            reach(vec![stop("catch-all", recipients), temps.clone()]),
            RuleReach::StoppedBy {
                rule: "catch-all".into()
            },
            "{recipients:?}"
        );
    }
    // Another domain, one address, a disabled rule, or a Stop after
    // Temps' rule: the mail still reaches Temps.
    let mut disabled = stop("off", &[]);
    disabled.enabled = false;
    for before in [
        stop("other", &["mail.example.org"]),
        stop("one-address", &["boss@in.example.com"]),
        disabled,
    ] {
        assert_eq!(
            reach(vec![before, temps.clone()]),
            RuleReach::Stored {
                rule: temps.name.clone()
            }
        );
    }
    assert_eq!(
        reach(vec![temps.clone(), stop("after", &[])]),
        RuleReach::Stored {
            rule: temps.name.clone()
        }
    );
    assert_eq!(reach(vec![stop("other", &["x.org"])]), RuleReach::Missing);
}

#[tokio::test]
async fn a_set_that_replaced_temps_set_under_its_name_is_the_users() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let aws = FakeAws::default();
    let fx = fixture(&db, None).await;
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();

    // Someone deletes Temps' set and creates their own under the same
    // name, with their rule, and activates it.
    {
        let mut state = aws.state.lock().unwrap();
        state.recreate_rule_set(TEMPS_RULE_SET);
        state
            .rule_sets
            .get_mut(TEMPS_RULE_SET)
            .unwrap()
            .push(ReceiptRuleSummary {
                name: "forward-to-helpdesk".into(),
                ..rule(&["Lambda"], "b", "t")
            });
    }
    let other = fixture_for_domain(&db, None, "in2.example.com").await;
    let setup = service(
        &db,
        other.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let plan = setup.plan(other.email_domain.id, WEBHOOK).await.unwrap();
    assert!(
        matches!(&plan.rule_set, RuleSetPlan::UserOwned { name, .. } if name == TEMPS_RULE_SET),
        "{:?}",
        plan.rule_set
    );
    let writes_before = mutations(&aws)
        .iter()
        .filter(|c| *c == "ses:CreateReceiptRule")
        .count();
    let outcome = setup
        .apply(other.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(outcome.domain.status, status::AWAITING_RULE);
    assert!(!outcome.domain.rule_set_owned_by_temps);
    assert_eq!(
        mutations(&aws)
            .iter()
            .filter(|c| *c == "ses:CreateReceiptRule")
            .count(),
        writes_before,
        "no rule is written into the user's set"
    );

    // Inactive, the same: never written to or activated.
    aws.state.lock().unwrap().active = None;
    let third = fixture_for_domain(&db, None, "in3.example.com").await;
    let setup = service(
        &db,
        third.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let plan = setup.plan(third.email_domain.id, WEBHOOK).await.unwrap();
    assert!(
        plan.blockers.iter().any(|b| b.contains("did not create")),
        "{:?}",
        plan.blockers
    );
    let error = setup
        .apply(third.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not create")),
        "{error}"
    );
    assert_eq!(aws.state.lock().unwrap().active, None);
}

/// Record that Temps started creating its set `claimed_ago` seconds ago and
/// did not get to record the result.
async fn interrupted_claim(db: &DatabaseConnection, claimed_ago: i64) {
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "INSERT INTO email_inbound_rule_sets (account_id, region, name, created_at) \
             VALUES ('123456789012', 'us-east-1', '{TEMPS_RULE_SET}', \
             now() - interval '{claimed_ago} seconds')"
        ),
    ))
    .await
    .unwrap();
}

#[tokio::test]
async fn setup_recovers_the_set_an_interrupted_run_created() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    // The last run created the set right after claiming it, then failed
    // to record it.
    interrupted_claim(&db, 5).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().make_rule_set(TEMPS_RULE_SET);
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let outcome = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();

    assert_eq!(outcome.domain.status, status::ACTIVE);
    assert!(outcome.domain.rule_set_owned_by_temps);
    assert_eq!(
        aws.state.lock().unwrap().active.as_deref(),
        Some(TEMPS_RULE_SET)
    );
    let record = email_inbound_rule_sets::Entity::find()
        .one(db.as_ref())
        .await
        .unwrap()
        .unwrap();
    assert!(record.confirmed_at.is_some());
    assert_eq!(
        record.aws_created_at,
        aws.state
            .lock()
            .unwrap()
            .created
            .get(TEMPS_RULE_SET)
            .copied()
    );
}

#[tokio::test]
async fn an_interrupted_claim_never_adopts_a_set_that_is_not_temps() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();

    // Created long after Temps' attempt: someone else's.
    let fx = fixture(&db, None).await;
    interrupted_claim(&db, 3600).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().make_rule_set(TEMPS_RULE_SET);
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not create")),
        "{error}"
    );

    // Created right then, but holding a rule Temps never writes.
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DbBackend::Postgres,
        "DELETE FROM email_inbound_rule_sets".to_string(),
    ))
    .await
    .unwrap();
    interrupted_claim(&db, 5).await;
    aws.state
        .lock()
        .unwrap()
        .rule_sets
        .get_mut(TEMPS_RULE_SET)
        .unwrap()
        .push(ReceiptRuleSummary {
            name: "forward-to-helpdesk".into(),
            ..rule(&["Lambda"], "b", "t")
        });
    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not create")),
        "{error}"
    );
    let calls = aws.calls();
    assert!(
        !calls.iter().any(|c| c == "ses:CreateReceiptRule"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == "ses:SetActiveReceiptRuleSet"),
        "{calls:?}"
    );
}

#[tokio::test]
async fn a_retention_call_that_fails_after_changing_s3_is_reverted() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, Some(30), WEBHOOK)
        .await
        .unwrap()
        .domain;
    let bucket = row.bucket.clone().unwrap();

    // The call times out after S3 applied 7 days.
    aws.state.lock().unwrap().fail_after_change = Some("s3:PutLifecycleConfiguration");
    setup.set_retention(row.id, 7).await.unwrap_err();

    assert_eq!(setup.get(row.id).await.unwrap().retention_days, 30);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(30));
}

#[test]
fn a_rule_covering_the_domain_through_a_parent_or_all_mail_stores_it() {
    let (bucket, topic) = ("b", "arn:aws:sns:us-east-1:1:t");
    let with = |recipients: &[&str]| ReceiptRuleSummary {
        recipients: recipients.iter().map(|r| r.to_string()).collect(),
        ..rule(&["S3"], bucket, topic)
    };
    assert!(rule_matches(&with(&[]), "in.example.com", bucket, topic));
    assert!(rule_matches(
        &with(&[".example.com"]),
        "in.example.com",
        bucket,
        topic
    ));
    assert!(rule_matches(
        &with(&["IN.EXAMPLE.COM"]),
        "in.example.com",
        bucket,
        topic
    ));
    // The parent domain itself, or one address, is not every address.
    assert!(!rule_matches(
        &with(&["example.com"]),
        "in.example.com",
        bucket,
        topic
    ));
    assert!(!rule_matches(
        &with(&["a@in.example.com"]),
        "in.example.com",
        bucket,
        topic
    ));
}

#[test]
fn a_recorded_set_is_temps_only_with_a_known_matching_creation_time() {
    let at = chrono::Utc::now();
    let record = |aws_created_at| email_inbound_rule_sets::Model {
        id: 1,
        account_id: "123456789012".into(),
        region: "us-east-1".into(),
        name: TEMPS_RULE_SET.into(),
        aws_created_at,
        confirmed_at: Some(at),
        created_at: at,
    };
    let set = |created_at| ActiveRuleSet {
        name: TEMPS_RULE_SET.into(),
        created_at,
        rules: vec![],
    };
    assert_eq!(
        set_ownership(Some(&record(Some(at))), &set(Some(at))),
        SetOwnership::Recorded
    );
    assert_eq!(
        set_ownership(
            Some(&record(Some(at))),
            &set(Some(at + chrono::Duration::seconds(1)))
        ),
        SetOwnership::NotTemps
    );
    // Two sets that report no creation time cannot be told apart.
    assert_eq!(
        set_ownership(Some(&record(None)), &set(None)),
        SetOwnership::NotTemps
    );
    assert_eq!(
        set_ownership(Some(&record(Some(at))), &set(None)),
        SetOwnership::NotTemps
    );
}

#[tokio::test]
async fn a_set_created_without_a_creation_time_is_not_used() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().omit_created_at = true;
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not report when")),
        "{error}"
    );
    assert!(!aws.calls().iter().any(|c| c == "ses:CreateReceiptRule"));
    assert_eq!(aws.state.lock().unwrap().active, None);
}

#[tokio::test]
async fn a_set_someone_creates_right_before_temps_does_is_never_adopted() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    aws.state.lock().unwrap().created_by_someone_on_create = Some(TEMPS_RULE_SET.into());
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );

    let error = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, InboundError::Precondition { reason, .. } if reason.contains("did not create")),
        "{error}"
    );
    // The claim is gone, so no later run takes the set for Temps' either.
    assert_eq!(
        email_inbound_rule_sets::Entity::find()
            .count(db.as_ref())
            .await
            .unwrap(),
        0
    );
    setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap_err();
    let calls = aws.calls();
    assert!(
        !calls.iter().any(|c| c == "ses:CreateReceiptRule"),
        "{calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c == "ses:SetActiveReceiptRuleSet"),
        "{calls:?}"
    );
}

#[tokio::test]
async fn a_set_replaced_while_setup_writes_its_rule_is_the_users() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let aws = FakeAws::default();
    let fx = fixture(&db, None).await;
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    // Temps' set is inactive; while setup writes the next domain's rule
    // into it, someone replaces it under the same name and activates that.
    {
        let mut state = aws.state.lock().unwrap();
        state.active = None;
        state.replace_after_put_rule = Some(TEMPS_RULE_SET.into());
    }
    let other = fixture_for_domain(&db, None, "in2.example.com").await;
    let setup = service(
        &db,
        other.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let outcome = setup
        .apply(other.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(outcome.domain.status, status::AWAITING_RULE);
    assert!(!outcome.domain.rule_set_owned_by_temps);
    assert!(outcome.manual_rule.is_some());
}

/// A catch-all rule that stops evaluation.
fn catch_all_stop(name: &str) -> ReceiptRuleSummary {
    ReceiptRuleSummary {
        name: name.into(),
        enabled: true,
        recipients: vec![],
        s3_actions: vec![],
        action_kinds: vec!["Stop".into()],
    }
}

#[tokio::test]
async fn an_earlier_stop_rule_keeps_temps_rule_from_being_reported_active() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    assert_eq!(row.status, status::ACTIVE);

    // In Temps' own set: running setup again updates the rule in place,
    // behind the Stop.
    aws.state
        .lock()
        .unwrap()
        .rule_sets
        .get_mut(TEMPS_RULE_SET)
        .unwrap()
        .insert(0, catch_all_stop("drop-all"));
    let outcome = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(outcome.domain.status, status::RULE_BLOCKED);
    assert!(outcome.domain.rule_set_owned_by_temps);
    let reason = outcome.domain.last_error.clone().unwrap();
    assert!(reason.contains("'drop-all'"), "{reason}");
    assert!(reason.contains("set-receipt-rule-position"), "{reason}");
    assert!(outcome.manual_rule.is_none());
    assert!(SetupService::manual_rule_for(&outcome.domain).is_none());
}

#[tokio::test]
async fn a_blocked_rule_in_the_users_set_gets_a_fix_not_a_create_command() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::with_user_rule_set("company-mail");
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let first = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(first.domain.status, status::AWAITING_RULE);
    // The user adds Temps' rule, behind a rule that stops everything.
    let added = ReceiptRuleSummary {
        name: first.domain.rule_name.clone(),
        recipients: vec![first.domain.domain.clone()],
        ..rule(
            &["S3"],
            first.domain.bucket.as_deref().unwrap(),
            first.domain.topic_arn.as_deref().unwrap(),
        )
    };
    {
        let mut state = aws.state.lock().unwrap();
        let rules = state.rule_sets.get_mut("company-mail").unwrap();
        rules.push(catch_all_stop("quarantine"));
        rules.push(added);
    }

    let blocked = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(blocked.domain.status, status::RULE_BLOCKED);
    assert!(blocked.manual_rule.is_none());
    assert!(SetupService::manual_rule_for(&setup.get(blocked.domain.id).await.unwrap()).is_none());
    let reason = blocked.domain.last_error.unwrap();
    assert!(reason.contains("'quarantine'"), "{reason}");
    assert!(reason.contains("company-mail"), "{reason}");

    // Fixed by the user: active.
    aws.state
        .lock()
        .unwrap()
        .rule_sets
        .get_mut("company-mail")
        .unwrap()
        .retain(|r| r.name != "quarantine");
    let fixed = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(fixed.domain.status, status::ACTIVE);
    assert_eq!(fixed.domain.last_error, None);
}

#[tokio::test]
async fn stopping_never_deletes_a_rule_from_a_set_that_replaced_temps_set() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    // Replaced under the same name, with a rule of the same name copied in.
    {
        let mut state = aws.state.lock().unwrap();
        state.recreate_rule_set(TEMPS_RULE_SET);
        state
            .rule_sets
            .get_mut(TEMPS_RULE_SET)
            .unwrap()
            .push(ReceiptRuleSummary {
                name: row.rule_name.clone(),
                ..rule(&["Lambda"], "b", "t")
            });
    }

    let left = setup.delete(row.id).await.unwrap();

    assert!(!aws.calls().iter().any(|c| c == "ses:DeleteReceiptRule"));
    assert!(
        left.iter()
            .any(|l| l.contains("no longer the one Temps created")),
        "{left:?}"
    );
    assert_eq!(
        aws.state.lock().unwrap().rule_sets[TEMPS_RULE_SET].len(),
        1,
        "the user's set is untouched"
    );
}

#[tokio::test]
async fn a_retention_update_uses_the_bucket_setup_created_meanwhile() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, Some(30), WEBHOOK)
        .await
        .unwrap()
        .domain;
    let bucket = row.bucket.clone().unwrap();
    // The update first reads a row with no bucket yet; setup records the
    // bucket before the update takes its lock.
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "UPDATE email_inbound_domains SET bucket = NULL WHERE id = {}",
            row.id
        ),
    ))
    .await
    .unwrap();
    aws.state.lock().unwrap().on_client_built = Some((
        db.clone(),
        format!(
            "UPDATE email_inbound_domains SET bucket = '{bucket}' WHERE id = {}",
            row.id
        ),
    ));

    let updated = setup.set_retention(row.id, 7).await.unwrap();

    assert_eq!(updated.retention_days, 7);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(7));
}

#[tokio::test]
async fn a_late_s3_write_is_undone_by_writing_the_kept_value_again() {
    let Some(test_db) = database().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, None).await;
    let aws = FakeAws::default();
    let setup = service(
        &db,
        fx.provider_service.clone(),
        &aws,
        Arc::new(FakeMx::default()),
    );
    let row = setup
        .apply(fx.email_domain.id, Some(30), WEBHOOK)
        .await
        .unwrap()
        .domain;
    let bucket = row.bucket.clone().unwrap();

    // The request for 7 days times out here and reaches S3 only after
    // the put-back to 30.
    aws.state.lock().unwrap().land_late = Some("s3:PutLifecycleConfiguration");
    setup.set_retention(row.id, 7).await.unwrap_err();
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(30));
    aws.land_late_writes();
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(7));
    let marked = setup.get(row.id).await.unwrap();
    assert_eq!(marked.retention_days, 30);
    assert!(marked.retention_reconcile_at.is_some());

    // Not yet: a request may still be in flight.
    assert_eq!(setup.reconcile_retention().await.unwrap(), 0);
    db.execute(sea_orm::Statement::from_string(
        sea_orm::DbBackend::Postgres,
        format!(
            "UPDATE email_inbound_domains SET retention_reconcile_at = now() - interval '1 \
             second' WHERE id = {}",
            row.id
        ),
    ))
    .await
    .unwrap();
    assert_eq!(setup.reconcile_retention().await.unwrap(), 1);
    assert_eq!(aws.state.lock().unwrap().buckets[&bucket].1, Some(30));
    assert_eq!(
        setup.get(row.id).await.unwrap().retention_reconcile_at,
        None
    );
    assert_eq!(setup.reconcile_retention().await.unwrap(), 0);
}
