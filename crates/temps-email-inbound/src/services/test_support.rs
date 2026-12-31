// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Fakes and fixtures shared by the service tests.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "test fixtures")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bytes::Bytes;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, DatabaseConnection, Statement};
use temps_core::EncryptionService;
use temps_email::providers::{EmailProviderType, SesCredentials};
use temps_email::ProviderService;
use temps_entities::{email_domains, email_providers};
use temps_test_utils::TestDatabase;

use super::{AwsFactory, MxResolver};
use crate::aws::{
    ActiveRuleSet, AwsCallError, InboundAws, ObjectPage, ObjectSummary, ReceiptRuleSummary,
    RuleSpec, S3ActionSummary, SesAccountState, SubscriptionState,
};
use crate::error::InboundError;

pub const ACCOUNT: &str = "123456789012";

#[derive(Default)]
pub struct FakeState {
    pub calls: Vec<String>,
    pub rule_sets: HashMap<String, Vec<ReceiptRuleSummary>>,
    pub active: Option<String>,
    /// Make `active_rule_set` fail (a region that does not receive).
    pub active_error: Option<AwsCallError>,
    /// Operation that answers AccessDenied.
    pub deny: Option<&'static str>,
    pub buckets: HashMap<String, (Option<String>, Option<i32>)>,
    pub objects: HashMap<(String, String), (Bytes, i64)>,
    pub topics: Vec<String>,
    pub subscriptions: Vec<(String, String, bool)>,
    pub production_access: bool,
    /// Region of every client the factory built, in order.
    pub regions: Vec<String>,
    /// Activate this set when a rule is next written: an operator
    /// activating their own set while setup runs.
    pub activate_during_put_rule: Option<String>,
    /// Operation that makes its change and then fails, like a call that
    /// times out after AWS applied it. Applies once.
    pub fail_after_change: Option<&'static str>,
    /// Operation that fails without effect, its change landing only when
    /// [`FakeAws::land_late_writes`] runs: a request that timed out here and
    /// reaches AWS later. Applies once.
    pub land_late: Option<&'static str>,
    pub late_writes: Vec<(String, i32)>,
    /// Listing a bucket never answers.
    pub list_hangs: bool,
    /// After the next rule write, delete this set and create it again under
    /// the same name (empty, new identity), and activate it.
    pub replace_after_put_rule: Option<String>,
    /// Someone creates this set right before the next create call.
    pub created_by_someone_on_create: Option<String>,
    /// Lookups miss this existing set until the next create call, which
    /// then finds it (a lookup that was already stale).
    pub hidden_until_create: Option<String>,
    /// Report no creation time for rule sets (some SES-compatible endpoints).
    pub omit_created_at: bool,
    /// Run this SQL when the next client is built: something that happens
    /// between a service's first read and its locked read.
    pub on_client_built: Option<(Arc<DatabaseConnection>, String)>,
    /// When each rule set was created, as AWS reports it.
    pub created: HashMap<String, chrono::DateTime<chrono::Utc>>,
    /// Sets created so far: keeps two sets' creation times apart.
    pub sets_created: i64,
}

impl FakeState {
    /// Create `name` (if missing) and give it a creation time.
    pub fn make_rule_set(&mut self, name: &str) {
        self.rule_sets.entry(name.to_string()).or_default();
        if !self.created.contains_key(name) {
            self.sets_created += 1;
            let now = chrono::Utc::now().timestamp_millis() + self.sets_created;
            let at = chrono::DateTime::from_timestamp_millis(now).unwrap();
            self.created.insert(name.to_string(), at);
        }
    }

    /// Delete `name` and create it again: same name, new identity.
    pub fn recreate_rule_set(&mut self, name: &str) {
        self.rule_sets.remove(name);
        self.created.remove(name);
        self.make_rule_set(name);
    }

    fn rule_set(&self, name: &str) -> Option<ActiveRuleSet> {
        if self.hidden_until_create.as_deref() == Some(name) {
            return None;
        }
        self.rule_sets.get(name).map(|rules| ActiveRuleSet {
            name: name.to_string(),
            created_at: if self.omit_created_at {
                None
            } else {
                self.created.get(name).copied()
            },
            rules: rules.clone(),
        })
    }
}

/// In-memory [`InboundAws`] that records every call.
#[derive(Default, Clone)]
pub struct FakeAws {
    pub state: Arc<Mutex<FakeState>>,
}

impl FakeAws {
    pub fn with_user_rule_set(name: &str) -> Self {
        let fake = Self::default();
        {
            let mut state = fake.state.lock().unwrap();
            state.make_rule_set(name);
            state.rule_sets.insert(
                name.to_string(),
                vec![ReceiptRuleSummary {
                    name: "forward-to-helpdesk".into(),
                    enabled: true,
                    recipients: vec!["help.example.com".into()],
                    s3_actions: vec![],
                    action_kinds: vec!["Lambda".into()],
                }],
            );
            state.active = Some(name.to_string());
        }
        fake
    }

    /// Apply the requests that timed out earlier, now, after anything
    /// written since.
    pub fn land_late_writes(&self) {
        let mut state = self.state.lock().unwrap();
        for (bucket, days) in std::mem::take(&mut state.late_writes) {
            state.buckets.entry(bucket).or_default().1 = Some(days);
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.state.lock().unwrap().calls.clone()
    }

    pub fn put_object(&self, bucket: &str, key: &str, body: &[u8]) {
        self.state.lock().unwrap().objects.insert(
            (bucket.to_string(), key.to_string()),
            (Bytes::copy_from_slice(body), chrono::Utc::now().timestamp()),
        );
    }

    /// [`Self::put_object`] for a message SES stored at `at`.
    pub fn put_object_at(
        &self,
        bucket: &str,
        key: &str,
        body: &[u8],
        at: chrono::DateTime<chrono::Utc>,
    ) {
        self.state.lock().unwrap().objects.insert(
            (bucket.to_string(), key.to_string()),
            (Bytes::copy_from_slice(body), at.timestamp()),
        );
    }

    pub fn has_object(&self, bucket: &str, key: &str) -> bool {
        self.state
            .lock()
            .unwrap()
            .objects
            .contains_key(&(bucket.to_string(), key.to_string()))
    }

    fn record(&self, operation: &'static str) -> Result<(), AwsCallError> {
        let mut state = self.state.lock().unwrap();
        state.calls.push(operation.to_string());
        if state.deny == Some(operation) {
            return Err(AwsCallError::new(
                operation,
                Some("AccessDenied"),
                format!("user/temps is not authorized to perform: {operation}"),
            ));
        }
        Ok(())
    }
}

fn summary(spec: &RuleSpec) -> ReceiptRuleSummary {
    ReceiptRuleSummary {
        name: spec.name.clone(),
        enabled: true,
        recipients: vec![spec.domain.clone()],
        s3_actions: vec![S3ActionSummary {
            bucket: spec.bucket.clone(),
            object_key_prefix: Some(spec.object_key_prefix.clone()),
            topic_arn: Some(spec.topic_arn.clone()),
        }],
        action_kinds: vec!["S3".into()],
    }
}

#[async_trait]
impl InboundAws for FakeAws {
    async fn account_id(&self) -> Result<String, AwsCallError> {
        self.record("sts:GetCallerIdentity")?;
        Ok(ACCOUNT.to_string())
    }

    async fn active_rule_set(&self) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        self.record("ses:DescribeActiveReceiptRuleSet")?;
        let state = self.state.lock().unwrap();
        if let Some(error) = &state.active_error {
            return Err(error.clone());
        }
        let hidden = state.hidden_until_create.as_deref();
        Ok(state
            .active
            .as_ref()
            .filter(|name| hidden != Some(name.as_str()))
            .map(|name| {
                state.rule_set(name).unwrap_or_else(|| ActiveRuleSet {
                    name: name.clone(),
                    created_at: None,
                    rules: Vec::new(),
                })
            }))
    }

    async fn create_rule_set(&self, name: &str) -> Result<bool, AwsCallError> {
        self.record("ses:CreateReceiptRuleSet")?;
        let mut state = self.state.lock().unwrap();
        if state.created_by_someone_on_create.as_deref() == Some(name) {
            state.created_by_someone_on_create = None;
            state.make_rule_set(name);
        }
        if state.hidden_until_create.as_deref() == Some(name) {
            state.hidden_until_create = None;
        }
        if state.rule_sets.contains_key(name) {
            return Ok(false);
        }
        state.make_rule_set(name);
        Ok(true)
    }

    async fn describe_rule_set(&self, name: &str) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        self.record("ses:DescribeReceiptRuleSet")?;
        Ok(self.state.lock().unwrap().rule_set(name))
    }

    async fn activate_rule_set(&self, name: &str) -> Result<(), AwsCallError> {
        self.record("ses:SetActiveReceiptRuleSet")?;
        self.state.lock().unwrap().active = Some(name.to_string());
        Ok(())
    }

    async fn describe_rule(
        &self,
        rule_set: &str,
        rule_name: &str,
    ) -> Result<Option<ReceiptRuleSummary>, AwsCallError> {
        self.record("ses:DescribeReceiptRule")?;
        Ok(self
            .state
            .lock()
            .unwrap()
            .rule_sets
            .get(rule_set)
            .and_then(|rules| rules.iter().find(|r| r.name == rule_name).cloned()))
    }

    async fn put_rule(&self, rule_set: &str, rule: &RuleSpec) -> Result<(), AwsCallError> {
        self.record("ses:CreateReceiptRule")?;
        let mut state = self.state.lock().unwrap();
        if let Some(name) = state.activate_during_put_rule.take() {
            state.make_rule_set(&name);
            state.active = Some(name);
        }
        let rules = state.rule_sets.entry(rule_set.to_string()).or_default();
        // As SES: an update keeps the rule's place; a new rule created
        // without a position goes first.
        match rules.iter_mut().find(|r| r.name == rule.name) {
            Some(existing) => *existing = summary(rule),
            None => rules.insert(0, summary(rule)),
        }
        if let Some(name) = state.replace_after_put_rule.take() {
            state.recreate_rule_set(&name);
            state.active = Some(name);
        }
        Ok(())
    }

    async fn delete_rule(&self, rule_set: &str, rule_name: &str) -> Result<(), AwsCallError> {
        self.record("ses:DeleteReceiptRule")?;
        if let Some(rules) = self.state.lock().unwrap().rule_sets.get_mut(rule_set) {
            rules.retain(|r| r.name != rule_name);
        }
        Ok(())
    }

    async fn ensure_bucket(&self, bucket: &str) -> Result<(), AwsCallError> {
        self.record("s3:CreateBucket")?;
        self.state
            .lock()
            .unwrap()
            .buckets
            .entry(bucket.to_string())
            .or_default();
        Ok(())
    }

    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), AwsCallError> {
        self.record("s3:PutBucketPolicy")?;
        self.state
            .lock()
            .unwrap()
            .buckets
            .entry(bucket.to_string())
            .or_default()
            .0 = Some(policy.to_string());
        Ok(())
    }

    async fn bucket_policy(&self, bucket: &str) -> Result<Option<String>, AwsCallError> {
        self.record("s3:GetBucketPolicy")?;
        match self.state.lock().unwrap().buckets.get(bucket) {
            Some((policy, _)) => Ok(policy.clone()),
            None => Err(AwsCallError::new(
                "s3:GetBucketPolicy",
                Some("NoSuchBucket"),
                "missing",
            )),
        }
    }

    async fn put_bucket_expiration(&self, bucket: &str, days: i32) -> Result<(), AwsCallError> {
        self.record("s3:PutLifecycleConfiguration")?;
        let mut state = self.state.lock().unwrap();
        if state.land_late == Some("s3:PutLifecycleConfiguration") {
            state.land_late = None;
            state.late_writes.push((bucket.to_string(), days));
            return Err(AwsCallError::new(
                "s3:PutLifecycleConfiguration",
                None,
                "operation timeout exceeded",
            ));
        }
        state.buckets.entry(bucket.to_string()).or_default().1 = Some(days);
        if state.fail_after_change == Some("s3:PutLifecycleConfiguration") {
            state.fail_after_change = None;
            return Err(AwsCallError::new(
                "s3:PutLifecycleConfiguration",
                None,
                "operation timeout exceeded",
            ));
        }
        Ok(())
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        _max_bytes: u64,
    ) -> Result<Bytes, AwsCallError> {
        self.record("s3:GetObject")?;
        self.state
            .lock()
            .unwrap()
            .objects
            .get(&(bucket.to_string(), key.to_string()))
            .map(|(body, _)| body.clone())
            .ok_or_else(|| AwsCallError::new("s3:GetObject", Some("NoSuchKey"), key.to_string()))
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), AwsCallError> {
        self.record("s3:DeleteObject")?;
        self.state
            .lock()
            .unwrap()
            .objects
            .remove(&(bucket.to_string(), key.to_string()));
        Ok(())
    }

    async fn list_objects_after(
        &self,
        bucket: &str,
        prefix: &str,
        after: Option<&str>,
        limit: i32,
    ) -> Result<ObjectPage, AwsCallError> {
        self.record("s3:ListBucket")?;
        let hangs = self.state.lock().unwrap().list_hangs;
        if hangs {
            std::future::pending::<()>().await;
        }
        let state = self.state.lock().unwrap();
        let mut objects: Vec<ObjectSummary> = state
            .objects
            .iter()
            .filter(|((b, k), _)| b == bucket && k.starts_with(prefix))
            .filter(|((_, k), _)| after.is_none_or(|after| k.as_str() > after))
            .map(|((_, k), (_, at))| ObjectSummary {
                key: k.clone(),
                last_modified_unix: Some(*at),
            })
            .collect();
        // As S3: in key order, and at most `limit` a page.
        objects.sort_by(|a, b| a.key.cmp(&b.key));
        let more = objects.len() > limit as usize;
        objects.truncate(limit as usize);
        Ok(ObjectPage { objects, more })
    }

    async fn create_topic(&self, name: &str) -> Result<String, AwsCallError> {
        self.record("sns:CreateTopic")?;
        let arn = format!("arn:aws:sns:us-east-1:{ACCOUNT}:{name}");
        let mut state = self.state.lock().unwrap();
        if !state.topics.contains(&arn) {
            state.topics.push(arn.clone());
        }
        Ok(arn)
    }

    async fn set_topic_policy(&self, _topic_arn: &str, _policy: &str) -> Result<(), AwsCallError> {
        self.record("sns:SetTopicAttributes")
    }

    async fn subscribe(
        &self,
        topic_arn: &str,
        _protocol: &str,
        endpoint: &str,
    ) -> Result<(), AwsCallError> {
        self.record("sns:Subscribe")?;
        let mut state = self.state.lock().unwrap();
        if !state
            .subscriptions
            .iter()
            .any(|(t, e, _)| t == topic_arn && e == endpoint)
        {
            state
                .subscriptions
                .push((topic_arn.to_string(), endpoint.to_string(), false));
        }
        Ok(())
    }

    async fn subscription_state(
        &self,
        topic_arn: &str,
        endpoint: &str,
    ) -> Result<SubscriptionState, AwsCallError> {
        self.record("sns:ListSubscriptionsByTopic")?;
        Ok(self
            .state
            .lock()
            .unwrap()
            .subscriptions
            .iter()
            .find(|(t, e, _)| t == topic_arn && e == endpoint)
            .map(|(_, _, confirmed)| {
                if *confirmed {
                    SubscriptionState::Confirmed
                } else {
                    SubscriptionState::PendingConfirmation
                }
            })
            .unwrap_or(SubscriptionState::Missing))
    }

    async fn ses_account(&self) -> Result<SesAccountState, AwsCallError> {
        self.record("ses:GetAccount")?;
        Ok(SesAccountState {
            production_access: self.state.lock().unwrap().production_access,
            max_24_hour_send: Some(200.0),
            sent_last_24_hours: Some(3.0),
        })
    }
}

pub struct FakeFactory(pub FakeAws);

#[async_trait]
impl AwsFactory for FakeFactory {
    async fn for_provider(
        &self,
        _provider: &email_providers::Model,
        region: &str,
    ) -> Result<Arc<dyn InboundAws>, InboundError> {
        let hook = {
            let mut state = self.0.state.lock().unwrap();
            state.regions.push(region.to_string());
            state.on_client_built.take()
        };
        if let Some((db, sql)) = hook {
            db.execute(Statement::from_string(sea_orm::DbBackend::Postgres, sql))
                .await
                .unwrap();
        }
        Ok(Arc::new(self.0.clone()))
    }
}

/// MX answers keyed by domain; unknown domains have no MX.
#[derive(Default)]
pub struct FakeMx(pub Mutex<HashMap<String, Vec<String>>>);

impl FakeMx {
    pub fn set(&self, domain: &str, hosts: &[&str]) {
        self.0.lock().unwrap().insert(
            domain.to_string(),
            hosts.iter().map(|h| h.to_string()).collect(),
        );
    }
}

#[async_trait]
impl MxResolver for FakeMx {
    async fn mx_hosts(&self, domain: &str) -> Result<Vec<String>, String> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .get(domain)
            .cloned()
            .unwrap_or_default())
    }
}

pub fn encryption() -> Arc<EncryptionService> {
    Arc::new(
        EncryptionService::new("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
            .unwrap(),
    )
}

pub async fn database() -> Option<TestDatabase> {
    match TestDatabase::with_migrations().await {
        Ok(db) => Some(db),
        Err(error) if temps_test_utils::is_container_runtime_unavailable(&format!("{error:#}")) => {
            eprintln!("Docker unavailable, skipping inbound email database test: {error:#}");
            None
        }
        Err(error) => panic!("inbound email test database setup failed: {error:#}"),
    }
}

pub struct Fixture {
    pub provider_service: Arc<ProviderService>,
    pub email_domain: email_domains::Model,
    pub project_id: i32,
}

/// An SES provider, a verified `in.example.com` and a project.
pub async fn fixture(db: &Arc<DatabaseConnection>, endpoint_url: Option<String>) -> Fixture {
    fixture_for_domain(db, endpoint_url, "in.example.com").await
}

pub async fn fixture_for_domain(
    db: &Arc<DatabaseConnection>,
    endpoint_url: Option<String>,
    domain: &str,
) -> Fixture {
    let provider_service = Arc::new(ProviderService::new(db.clone(), encryption()));
    // Stored directly, as `ProviderService::create` would store it: creating
    // a provider through the service checks its credentials against AWS,
    // which these fake credentials must never reach.
    let credentials = serde_json::to_string(&SesCredentials {
        access_key_id: "test".into(),
        secret_access_key: "test".into(),
        endpoint_url,
    })
    .unwrap();
    let provider = email_providers::ActiveModel {
        name: Set("SES".into()),
        provider_type: Set(EmailProviderType::Ses.to_string()),
        region: Set("us-east-1".into()),
        credentials: Set(encryption().encrypt_string(&credentials).unwrap()),
        is_active: Set(true),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let email_domain = email_domains::ActiveModel {
        provider_id: Set(provider.id),
        domain: Set(domain.to_string()),
        status: Set("verified".into()),
        ..Default::default()
    }
    .insert(db.as_ref())
    .await
    .unwrap();
    let slug = format!("inbound-{}", uuid::Uuid::new_v4().simple());
    let row = db
        .query_one(Statement::from_string(
            sea_orm::DbBackend::Postgres,
            format!(
                "INSERT INTO projects(name,repo_name,repo_owner,directory,main_branch,preset,slug,created_at,updated_at) \
                 VALUES('Inbound','','','.','main','dockerfile','{slug}',now(),now()) RETURNING id"
            ),
        ))
        .await
        .unwrap()
        .unwrap();
    Fixture {
        provider_service,
        email_domain,
        project_id: row.try_get("", "id").unwrap(),
    }
}

/// [`temps_core::JobQueue`] that records sent jobs.
#[derive(Default, Clone)]
pub struct RecordingQueue(pub Arc<Mutex<Vec<temps_core::Job>>>);

impl RecordingQueue {
    pub fn received(&self) -> Vec<temps_core::EmailReceivedJob> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|job| match job {
                temps_core::Job::EmailReceived(job) => Some((**job).clone()),
                _ => None,
            })
            .collect()
    }
}

struct ClosedReceiver;

#[async_trait]
impl temps_core::JobReceiver for ClosedReceiver {
    async fn recv(&mut self) -> Result<temps_core::Job, temps_core::QueueError> {
        Err(temps_core::QueueError::ChannelClosed)
    }
}

#[async_trait]
impl temps_core::JobQueue for RecordingQueue {
    async fn send(&self, job: temps_core::Job) -> Result<(), temps_core::QueueError> {
        self.0.lock().unwrap().push(job);
        Ok(())
    }

    fn subscribe(&self) -> Box<dyn temps_core::JobReceiver> {
        Box::new(ClosedReceiver)
    }
}
