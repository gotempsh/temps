// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The real AWS SDK code against LocalStack (community 3.0): SNS, S3, STS
//! and SES v1 receipt rules. Skips when Docker is unavailable.
//!
//! LocalStack community does not implement `DescribeActiveReceiptRuleSet`
//! or `SetActiveReceiptRuleSet`, and it does not receive SMTP. The end-to-end
//! test therefore stands in for those two calls only (see [`LocalStackGaps`])
//! and plays SES's part by writing the message to the bucket and handing
//! ingest the notification SES would publish. Everything else is the SDK
//! talking to LocalStack.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use temps_email::providers::SesCredentials;
use temps_entities::email_providers;
use testcontainers::ContainerAsync;
use testcontainers::GenericImage;

use crate::aws::{
    ActiveRuleSet, AwsCallError, InboundAws, ObjectPage, ReceiptRuleSummary, RuleSpec,
    SdkInboundAws, SesAccountState, SubscriptionState,
};
use crate::error::InboundError;
use crate::mime::fixtures::multipart_message;
use crate::notification::fixtures::receipt_json;
use crate::services::test_support::{database, fixture, FakeMx, RecordingQueue};
use crate::services::{
    AddressInput, AwsFactory, IngestOutcome, IngestService, MailboxService, MessageFilter,
    ResourceNames, SdkAwsFactory, SetupService, OBJECT_PREFIX, TEMPS_RULE_SET,
};

const REGION: &str = "us-east-1";
/// LocalStack's fixed account.
const ACCOUNT: &str = "000000000000";
const WEBHOOK: &str = "https://temps.example.com/api/t/webhook/ses-inbound";

async fn start_localstack() -> Option<(ContainerAsync<GenericImage>, String)> {
    use temps_test_containers::TestContainerExt;
    use testcontainers::{runners::AsyncRunner, ImageExt};

    // Pinned to 3.0: newer LocalStack images require a license token.
    let container = match GenericImage::new("localstack/localstack", "3.0")
        .with_env_var("SERVICES", "s3,sns,ses,sts")
        .with_test_labels()
        .start()
        .await
    {
        Ok(container) => container,
        Err(error) => {
            eprintln!("Failed to start LocalStack ({error}), skipping inbound AWS test");
            return None;
        }
    };
    let port = container.get_host_port_ipv4(4566).await.ok()?;
    let endpoint = format!("http://127.0.0.1:{port}");
    let client = temps_core::http_client::client();
    for _ in 0..60 {
        if let Ok(response) = client
            .get(format!("{endpoint}/_localstack/health"))
            .send()
            .await
        {
            if response.status().is_success() {
                return Some((container, endpoint));
            }
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    eprintln!("LocalStack did not become healthy in 60s, skipping");
    None
}

fn credentials(endpoint: &str) -> SesCredentials {
    SesCredentials {
        access_key_id: "test".into(),
        secret_access_key: "test".into(),
        endpoint_url: Some(endpoint.to_string()),
    }
}

/// An S3 client for playing SES's part: writing the received message.
async fn s3(endpoint: &str) -> aws_sdk_s3::Client {
    let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(aws_config::Region::new(REGION))
        .credentials_provider(aws_sdk_s3::config::Credentials::new(
            "test", "test", None, None, "test",
        ))
        .endpoint_url(endpoint)
        .load()
        .await;
    aws_sdk_s3::Client::from_conf(
        aws_sdk_s3::config::Builder::from(&config)
            .force_path_style(true)
            .build(),
    )
}

async fn put(s3: &aws_sdk_s3::Client, bucket: &str, key: &str, body: Vec<u8>) {
    s3.put_object()
        .bucket(bucket)
        .key(key)
        .body(body.into())
        .send()
        .await
        .unwrap();
}

#[tokio::test]
async fn the_sdk_client_works_against_localstack() {
    let Some((_container, endpoint)) = start_localstack().await else {
        return;
    };
    let aws = SdkInboundAws::new(&credentials(&endpoint), REGION).await;

    assert_eq!(aws.account_id().await.unwrap(), ACCOUNT);

    // SNS: create (idempotent), policy, subscribe, state.
    let topic = aws.create_topic("temps-email-inbound-1").await.unwrap();
    assert_eq!(
        topic,
        aws.create_topic("temps-email-inbound-1").await.unwrap()
    );
    assert!(topic.ends_with(":temps-email-inbound-1"), "{topic}");
    aws.set_topic_policy(&topic, r#"{"Version":"2012-10-17","Statement":[]}"#)
        .await
        .unwrap();
    assert_eq!(
        aws.subscription_state(&topic, WEBHOOK).await.unwrap(),
        SubscriptionState::Missing
    );
    aws.subscribe(&topic, "https", WEBHOOK).await.unwrap();
    assert_ne!(
        aws.subscription_state(&topic, WEBHOOK).await.unwrap(),
        SubscriptionState::Missing
    );

    // S3: create twice, policy, expiration.
    let bucket = ResourceNames::bucket(ACCOUNT, REGION, 1, "in.example.com");
    aws.ensure_bucket(&bucket).await.unwrap();
    aws.ensure_bucket(&bucket).await.unwrap();
    assert_eq!(aws.bucket_policy(&bucket).await.unwrap(), None);
    let policy = crate::services::bucket_policy(&bucket, ACCOUNT);
    aws.put_bucket_policy(&bucket, &policy).await.unwrap();
    let stored = aws.bucket_policy(&bucket).await.unwrap().unwrap();
    assert!(stored.contains("ses.amazonaws.com"), "{stored}");
    aws.put_bucket_expiration(&bucket, 30).await.unwrap();

    // Objects: size cap, listing, deletion.
    let s3 = s3(&endpoint).await;
    let key = format!("{OBJECT_PREFIX}message-1");
    let raw = multipart_message("support@in.example.com");
    put(&s3, &bucket, &key, raw.clone()).await;
    assert_eq!(
        aws.get_object(&bucket, &key, 1 << 20).await.unwrap(),
        Bytes::from(raw.clone())
    );
    let too_big = aws.get_object(&bucket, &key, 10).await.unwrap_err();
    assert!(too_big.to_string().contains("s3:GetObject"), "{too_big}");
    // Page by page, as the recovery sweep reads a bucket.
    let first = format!("{OBJECT_PREFIX}page-1");
    let second = format!("{OBJECT_PREFIX}page-2");
    for key in [&second, &first] {
        put(&s3, &bucket, key, b"x".to_vec()).await;
    }
    let before = format!("{OBJECT_PREFIX}page-0");
    let page = aws
        .list_objects_after(&bucket, OBJECT_PREFIX, Some(&before), 1)
        .await
        .unwrap();
    assert_eq!(page.objects[0].key, first);
    assert_eq!(page.objects.len(), 1);
    assert!(page.objects[0].last_modified_unix.is_some());
    assert!(page.more);
    let page = aws
        .list_objects_after(&bucket, OBJECT_PREFIX, Some(&first), 1)
        .await
        .unwrap();
    assert_eq!(page.objects[0].key, second);
    assert!(!page.more);
    for key in [&first, &second] {
        aws.delete_object(&bucket, key).await.unwrap();
    }
    let error = aws.get_object(&bucket, &first, 100).await.unwrap_err();
    assert!(error.is_missing_object(), "{error}");

    let listed = aws.list_objects(&bucket, OBJECT_PREFIX, 10).await.unwrap();
    assert_eq!(
        listed.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(),
        [key.as_str()]
    );
    aws.delete_object(&bucket, &key).await.unwrap();
    assert!(aws
        .list_objects(&bucket, OBJECT_PREFIX, 10)
        .await
        .unwrap()
        .is_empty());

    // SES receipt rules: creating the set reports whether this call made
    // it (ownership is recorded only then); create then update the rule.
    assert_eq!(aws.describe_rule_set(TEMPS_RULE_SET).await.unwrap(), None);
    assert!(aws.create_rule_set(TEMPS_RULE_SET).await.unwrap());
    assert!(!aws.create_rule_set(TEMPS_RULE_SET).await.unwrap());
    let set = aws
        .describe_rule_set(TEMPS_RULE_SET)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.name, TEMPS_RULE_SET);
    // Its creation time is what tells Temps' set from a same-named one.
    assert!(set.created_at.is_some());
    assert_eq!(
        aws.describe_rule(TEMPS_RULE_SET, "temps-inbound-1")
            .await
            .unwrap(),
        None
    );
    let mut spec = RuleSpec {
        name: "temps-inbound-1".into(),
        domain: "in.example.com".into(),
        bucket: bucket.clone(),
        object_key_prefix: OBJECT_PREFIX.into(),
        topic_arn: topic.clone(),
    };
    aws.put_rule(TEMPS_RULE_SET, &spec).await.unwrap();
    let rule = aws
        .describe_rule(TEMPS_RULE_SET, "temps-inbound-1")
        .await
        .unwrap()
        .unwrap();
    assert!(rule.enabled);
    assert_eq!(rule.recipients, ["in.example.com"]);
    assert_eq!(rule.s3_actions[0].bucket, bucket);
    assert_eq!(
        rule.s3_actions[0].topic_arn.as_deref(),
        Some(topic.as_str())
    );
    spec.domain = "in2.example.com".into();
    aws.put_rule(TEMPS_RULE_SET, &spec).await.unwrap();
    let rule = aws
        .describe_rule(TEMPS_RULE_SET, "temps-inbound-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        rule.recipients,
        ["in2.example.com"],
        "put_rule updates in place"
    );

    // What LocalStack community leaves out, recorded so a LocalStack upgrade
    // that adds it is noticed.
    match aws.active_rule_set().await {
        Ok(active) => eprintln!("LocalStack now answers DescribeActiveReceiptRuleSet: {active:?}"),
        Err(error) => eprintln!("LocalStack lacks DescribeActiveReceiptRuleSet: {error}"),
    }
}

/// The two receipt-rule-set calls LocalStack community lacks, kept in
/// memory; every other call goes to LocalStack through the SDK.
struct LocalStackGaps {
    inner: Arc<dyn InboundAws>,
    active: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl InboundAws for LocalStackGaps {
    async fn account_id(&self) -> Result<String, AwsCallError> {
        self.inner.account_id().await
    }
    async fn active_rule_set(&self) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        let active = self.active.lock().unwrap().clone();
        match active {
            Some(name) => self.inner.describe_rule_set(&name).await,
            None => Ok(None),
        }
    }
    async fn describe_rule_set(&self, name: &str) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        self.inner.describe_rule_set(name).await
    }
    async fn create_rule_set(&self, name: &str) -> Result<bool, AwsCallError> {
        self.inner.create_rule_set(name).await
    }
    async fn activate_rule_set(&self, name: &str) -> Result<(), AwsCallError> {
        *self.active.lock().unwrap() = Some(name.to_string());
        Ok(())
    }
    async fn describe_rule(
        &self,
        rule_set: &str,
        rule_name: &str,
    ) -> Result<Option<ReceiptRuleSummary>, AwsCallError> {
        self.inner.describe_rule(rule_set, rule_name).await
    }
    async fn put_rule(&self, rule_set: &str, rule: &RuleSpec) -> Result<(), AwsCallError> {
        self.inner.put_rule(rule_set, rule).await
    }
    async fn delete_rule(&self, rule_set: &str, rule_name: &str) -> Result<(), AwsCallError> {
        self.inner.delete_rule(rule_set, rule_name).await
    }
    async fn ensure_bucket(&self, bucket: &str) -> Result<(), AwsCallError> {
        self.inner.ensure_bucket(bucket).await
    }
    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), AwsCallError> {
        self.inner.put_bucket_policy(bucket, policy).await
    }
    async fn bucket_policy(&self, bucket: &str) -> Result<Option<String>, AwsCallError> {
        self.inner.bucket_policy(bucket).await
    }
    async fn put_bucket_expiration(&self, bucket: &str, days: i32) -> Result<(), AwsCallError> {
        self.inner.put_bucket_expiration(bucket, days).await
    }
    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: u64,
    ) -> Result<Bytes, AwsCallError> {
        self.inner.get_object(bucket, key, max_bytes).await
    }
    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), AwsCallError> {
        self.inner.delete_object(bucket, key).await
    }
    async fn list_objects_after(
        &self,
        bucket: &str,
        prefix: &str,
        after: Option<&str>,
        limit: i32,
    ) -> Result<ObjectPage, AwsCallError> {
        self.inner
            .list_objects_after(bucket, prefix, after, limit)
            .await
    }
    async fn create_topic(&self, name: &str) -> Result<String, AwsCallError> {
        self.inner.create_topic(name).await
    }
    async fn set_topic_policy(&self, topic_arn: &str, policy: &str) -> Result<(), AwsCallError> {
        self.inner.set_topic_policy(topic_arn, policy).await
    }
    async fn subscribe(
        &self,
        topic_arn: &str,
        protocol: &str,
        endpoint: &str,
    ) -> Result<(), AwsCallError> {
        self.inner.subscribe(topic_arn, protocol, endpoint).await
    }
    async fn subscription_state(
        &self,
        topic_arn: &str,
        endpoint: &str,
    ) -> Result<SubscriptionState, AwsCallError> {
        self.inner.subscription_state(topic_arn, endpoint).await
    }
    async fn ses_account(&self) -> Result<SesAccountState, AwsCallError> {
        self.inner.ses_account().await
    }
}

/// [`SdkAwsFactory`] (the production factory: decrypts the provider's
/// stored credentials) with [`LocalStackGaps`] around its client.
struct LocalStackFactory {
    inner: SdkAwsFactory,
    active: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl AwsFactory for LocalStackFactory {
    async fn for_provider(
        &self,
        provider: &email_providers::Model,
        region: &str,
    ) -> Result<Arc<dyn InboundAws>, InboundError> {
        Ok(Arc::new(LocalStackGaps {
            inner: self.inner.for_provider(provider, region).await?,
            active: self.active.clone(),
        }))
    }
}

#[tokio::test]
async fn setup_then_ingest_round_trips_through_localstack() {
    let Some(test_db) = database().await else {
        return;
    };
    let Some((_container, endpoint)) = start_localstack().await else {
        return;
    };
    let db = test_db.db.clone();
    let fx = fixture(&db, Some(endpoint.clone())).await;
    let active = Arc::new(Mutex::new(None));
    let factory: Arc<dyn AwsFactory> = Arc::new(LocalStackFactory {
        inner: SdkAwsFactory::new(fx.provider_service.clone()),
        active: active.clone(),
    });
    let setup = SetupService::new(
        db.clone(),
        fx.provider_service.clone(),
        factory.clone(),
        Arc::new(FakeMx::default()),
    );

    // Setup creates everything in LocalStack and activates Temps' set.
    let plan = setup.plan(fx.email_domain.id, WEBHOOK).await.unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    let domain = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap()
        .domain;
    assert_eq!(domain.status, "active", "{:?}", domain.last_error);
    assert_eq!(active.lock().unwrap().as_deref(), Some(TEMPS_RULE_SET));
    let bucket = domain.bucket.clone().unwrap();
    let topic = domain.topic_arn.clone().unwrap();
    assert_eq!(
        bucket,
        ResourceNames::bucket(ACCOUNT, REGION, fx.email_domain.id, &fx.email_domain.domain)
    );

    let aws = SdkInboundAws::new(&credentials(&endpoint), REGION).await;
    let rule = aws
        .describe_rule(TEMPS_RULE_SET, &domain.rule_name)
        .await
        .unwrap()
        .expect("setup created the receipt rule in LocalStack");
    assert_eq!(rule.recipients, ["in.example.com"]);
    assert_eq!(rule.s3_actions[0].bucket, bucket);
    assert_eq!(
        rule.s3_actions[0].object_key_prefix.as_deref(),
        Some(OBJECT_PREFIX)
    );
    assert_eq!(
        rule.s3_actions[0].topic_arn.as_deref(),
        Some(topic.as_str())
    );
    assert!(aws
        .bucket_policy(&bucket)
        .await
        .unwrap()
        .unwrap()
        .contains(ACCOUNT));
    assert_ne!(
        aws.subscription_state(&topic, WEBHOOK).await.unwrap(),
        SubscriptionState::Missing
    );
    // Running setup again changes nothing and fails nothing.
    let again = setup
        .apply(fx.email_domain.id, None, WEBHOOK)
        .await
        .unwrap();
    assert_eq!(again.domain.status, "active");

    let jobs = RecordingQueue::default();
    let ingest = IngestService::new(
        db.clone(),
        fx.provider_service.clone(),
        factory.clone(),
        Arc::new(jobs.clone()),
    );
    let mailbox = MailboxService::new(db.clone(), fx.provider_service.clone(), factory);
    mailbox
        .create_address(
            AddressInput {
                inbound_domain_id: domain.id,
                project_id: fx.project_id,
                local_part: "support".into(),
                name: None,
                deliver_suspicious: false,
            },
            temps_email::services::DomainAuthority::InstanceAdmin,
        )
        .await
        .unwrap();

    // SES's part: the message lands in the bucket, then the notification.
    let s3 = s3(&endpoint).await;
    let key = format!("{OBJECT_PREFIX}ses-message-1");
    put(
        &s3,
        &bucket,
        &key,
        multipart_message("support+42@in.example.com"),
    )
    .await;
    let notification = receipt_json(
        "ses-message-1",
        &["support+42@in.example.com"],
        &bucket,
        &key,
        &topic,
    );
    let outcome = ingest.ingest(&topic, &notification).await.unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Processed { stored: 1, .. }),
        "{outcome:?}"
    );
    // The same notification again (SNS retries) stores nothing new.
    let outcome = ingest.ingest(&topic, &notification).await.unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Processed { stored: 0, .. }),
        "{outcome:?}"
    );
    let announced = jobs.received();
    assert_eq!(announced.len(), 1);
    assert_eq!(announced[0].plus_tag.as_deref(), Some("42"));

    let (messages, total) = mailbox
        .list_messages(
            MessageFilter {
                after: None,
                project_id: Some(fx.project_id),
                ..Default::default()
            },
            1,
            20,
        )
        .await
        .unwrap();
    assert_eq!(total, 1);
    let message = mailbox
        .get_message(messages[0].id, Some(fx.project_id))
        .await
        .unwrap();
    assert_eq!(message.message.s3_bucket, bucket);
    assert!(message.message.text_body.unwrap().contains("424242"));
    // The attachment is decoded from the object in LocalStack's S3.
    let attachment = &message.attachments[0];
    let (bytes, content_type, filename) = mailbox
        .attachment(messages[0].id, attachment.id)
        .await
        .unwrap();
    assert_eq!(bytes.len() as i64, attachment.size_bytes);
    assert_eq!(content_type, attachment.content_type);
    assert_eq!(filename, attachment.filename);

    // Mail only for addresses nobody set up: logged, and its object deleted
    // from the bucket so no body is kept.
    let unrouted_key = format!("{OBJECT_PREFIX}ses-message-2");
    put(
        &s3,
        &bucket,
        &unrouted_key,
        multipart_message("nobody@in.example.com"),
    )
    .await;
    let notification = receipt_json(
        "ses-message-2",
        &["nobody@in.example.com"],
        &bucket,
        &unrouted_key,
        &topic,
    );
    let outcome = ingest.ingest(&topic, &notification).await.unwrap();
    assert!(
        matches!(outcome, IngestOutcome::Processed { unrouted: 1, .. }),
        "{outcome:?}"
    );
    let remaining: Vec<String> = aws
        .list_objects(&bucket, OBJECT_PREFIX, 10)
        .await
        .unwrap()
        .into_iter()
        .map(|o| o.key)
        .collect();
    assert_eq!(remaining, [key]);

    // Retention reaches the bucket's lifecycle rule.
    setup.set_retention(domain.id, 7).await.unwrap();

    // Stopping removes Temps' rule from Temps' own set and leaves the rest.
    // LocalStack community lacks DeleteReceiptRule, which must then be
    // reported as left in AWS rather than silently claimed.
    let left = setup.delete(domain.id).await.unwrap();
    assert!(left.iter().any(|item| item.contains(&bucket)), "{left:?}");
    assert!(left.iter().any(|item| item.contains(&topic)), "{left:?}");
    let rule_left = aws
        .describe_rule(TEMPS_RULE_SET, &domain.rule_name)
        .await
        .unwrap()
        .is_some();
    assert_eq!(
        rule_left,
        left.iter().any(|item| item.contains("removing it failed")),
        "{left:?}"
    );
}
