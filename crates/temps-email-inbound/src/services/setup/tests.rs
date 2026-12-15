// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Setup orchestration against a fake AWS and a real (Docker) database.

use std::sync::Arc;

use super::*;
use crate::services::test_support::{database, fixture, FakeAws, FakeFactory, FakeMx};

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
            format!(
                "temps-inbound-123456789012-us-east-1-{}",
                fx.email_domain.id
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
