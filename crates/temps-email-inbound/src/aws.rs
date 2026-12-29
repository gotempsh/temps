// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The AWS calls receiving needs, behind one trait.
//!
//! Setup, ingest and the health check talk to [`InboundAws`], never to an SDK
//! client directly. The SDK implementation ([`SdkInboundAws`]) is built from
//! the SES provider's stored credentials; tests swap in a fake to exercise
//! the orchestration (an existing active rule set, AccessDenied on one step)
//! that LocalStack cannot emulate.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_ses::error::ProvideErrorMetadata;
use bytes::Bytes;
use temps_email::providers::SesCredentials;

/// A failed AWS call: which operation, AWS's error code and its message,
/// kept verbatim because the operator needs the real reason to act.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwsCallError {
    pub operation: &'static str,
    pub code: Option<String>,
    pub message: String,
}

impl AwsCallError {
    pub fn new(operation: &'static str, code: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            operation,
            code: code.map(str::to_string),
            message: message.into(),
        }
    }

    /// AWS refused the call for lack of an IAM permission.
    pub fn is_access_denied(&self) -> bool {
        matches!(
            self.code.as_deref(),
            Some("AccessDenied" | "AccessDeniedException" | "AuthorizationError")
        ) || self.message.contains("not authorized to perform")
    }

    /// The object does not exist (any more).
    pub fn is_missing_object(&self) -> bool {
        self.has_code(&["NoSuchKey"])
    }

    fn has_code(&self, codes: &[&str]) -> bool {
        self.code
            .as_deref()
            .is_some_and(|code| codes.contains(&code))
    }
}

impl fmt::Display for AwsCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.code {
            Some(code) => write!(f, "{} failed ({code}): {}", self.operation, self.message),
            None => write!(f, "{} failed: {}", self.operation, self.message),
        }
    }
}

impl std::error::Error for AwsCallError {}

/// Codes meaning a rule set or rule with that name already exists: SES's
/// own, and the ones SES-compatible endpoints (LocalStack) answer with.
const ALREADY_EXISTS: &[&str] = &[
    "AlreadyExists",
    "AlreadyExistsException",
    "RuleSetNameAlreadyExists",
    "RuleAlreadyExists",
];

fn sdk_error<E>(operation: &'static str, error: E) -> AwsCallError
where
    E: ProvideErrorMetadata + std::error::Error + Send + Sync + 'static,
{
    let code = error.code().map(str::to_string);
    let message = error
        .message()
        .map(str::to_string)
        .unwrap_or_else(|| aws_sdk_ses::error::DisplayErrorContext(&error).to_string());
    AwsCallError {
        operation,
        code,
        message,
    }
}

/// One rule in a receipt rule set, reduced to what Temps shows and checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptRuleSummary {
    pub name: String,
    pub enabled: bool,
    pub recipients: Vec<String>,
    /// `(bucket, object_key_prefix, topic_arn)` of each S3 action.
    pub s3_actions: Vec<S3ActionSummary>,
    /// Kinds of the rule's actions, e.g. `S3`, `Lambda`, `Stop`, in order.
    pub action_kinds: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3ActionSummary {
    pub bucket: String,
    pub object_key_prefix: Option<String>,
    pub topic_arn: Option<String>,
}

/// A receipt rule set: the region's active one, or one looked up by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveRuleSet {
    pub name: String,
    /// When AWS created the set. With the name, this identifies the set: a
    /// set deleted and created again under the same name has a new one.
    /// `None` only from SES-compatible endpoints that do not report it.
    pub created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub rules: Vec<ReceiptRuleSummary>,
}

/// The rule Temps adds: one catch-all rule per receiving domain that stores
/// each message in S3 and notifies the topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleSpec {
    pub name: String,
    pub domain: String,
    pub bucket: String,
    pub object_key_prefix: String,
    pub topic_arn: String,
}

/// State of the HTTP(S) subscription for an endpoint on a topic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionState {
    Missing,
    PendingConfirmation,
    Confirmed,
}

/// An object in the inbound bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectSummary {
    pub key: String,
    pub last_modified_unix: Option<i64>,
}

/// One page of a bucket listing, in key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectPage {
    pub objects: Vec<ObjectSummary>,
    /// More objects follow the last one here.
    pub more: bool,
}

/// SES account facts for the sending checks.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SesAccountState {
    pub production_access: bool,
    pub max_24_hour_send: Option<f64>,
    pub sent_last_24_hours: Option<f64>,
}

#[async_trait]
pub trait InboundAws: Send + Sync {
    /// Account ID of the credentials (STS GetCallerIdentity).
    async fn account_id(&self) -> Result<String, AwsCallError>;
    /// The active receipt rule set, `None` if no set is active. An error here
    /// also means the region does not receive mail at all.
    async fn active_rule_set(&self) -> Result<Option<ActiveRuleSet>, AwsCallError>;
    /// Create a rule set. `Ok(true)` when this call created it, `Ok(false)`
    /// when a set with that name already existed (whoever made it).
    async fn create_rule_set(&self, name: &str) -> Result<bool, AwsCallError>;
    async fn activate_rule_set(&self, name: &str) -> Result<(), AwsCallError>;
    /// The rule set named `name`, `None` if it does not exist.
    async fn describe_rule_set(&self, name: &str) -> Result<Option<ActiveRuleSet>, AwsCallError>;
    async fn describe_rule(
        &self,
        rule_set: &str,
        rule_name: &str,
    ) -> Result<Option<ReceiptRuleSummary>, AwsCallError>;
    /// Create the rule, or update it in place if one with its name exists.
    async fn put_rule(&self, rule_set: &str, rule: &RuleSpec) -> Result<(), AwsCallError>;
    async fn delete_rule(&self, rule_set: &str, rule_name: &str) -> Result<(), AwsCallError>;

    /// Create the bucket; succeeds if this account already owns it.
    async fn ensure_bucket(&self, bucket: &str) -> Result<(), AwsCallError>;
    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), AwsCallError>;
    async fn bucket_policy(&self, bucket: &str) -> Result<Option<String>, AwsCallError>;
    async fn put_bucket_expiration(&self, bucket: &str, days: i32) -> Result<(), AwsCallError>;
    /// Read an object, refusing one larger than `max_bytes`.
    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: u64,
    ) -> Result<Bytes, AwsCallError>;
    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), AwsCallError>;
    /// Up to `limit` objects under `prefix`.
    async fn list_objects(
        &self,
        bucket: &str,
        prefix: &str,
        limit: i32,
    ) -> Result<Vec<ObjectSummary>, AwsCallError> {
        Ok(self
            .list_objects_after(bucket, prefix, None, limit)
            .await?
            .objects)
    }
    /// Up to `limit` objects under `prefix` whose key sorts after `after`.
    async fn list_objects_after(
        &self,
        bucket: &str,
        prefix: &str,
        after: Option<&str>,
        limit: i32,
    ) -> Result<ObjectPage, AwsCallError>;

    /// Create the topic (idempotent) and return its ARN.
    async fn create_topic(&self, name: &str) -> Result<String, AwsCallError>;
    async fn set_topic_policy(&self, topic_arn: &str, policy: &str) -> Result<(), AwsCallError>;
    async fn subscribe(
        &self,
        topic_arn: &str,
        protocol: &str,
        endpoint: &str,
    ) -> Result<(), AwsCallError>;
    async fn subscription_state(
        &self,
        topic_arn: &str,
        endpoint: &str,
    ) -> Result<SubscriptionState, AwsCallError>;

    /// SESv2 GetAccount: sandbox and quota.
    async fn ses_account(&self) -> Result<SesAccountState, AwsCallError>;
}

/// [`InboundAws`] over the AWS SDK, for one provider's credentials and region.
pub struct SdkInboundAws {
    ses: aws_sdk_ses::Client,
    sesv2: aws_sdk_sesv2::Client,
    s3: aws_sdk_s3::Client,
    sns: aws_sdk_sns::Client,
    sts: aws_sdk_sts::Client,
    region: String,
}

impl SdkInboundAws {
    pub async fn new(credentials: &SesCredentials, region: &str) -> Self {
        let creds = aws_sdk_ses::config::Credentials::new(
            &credentials.access_key_id,
            &credentials.secret_access_key,
            None,
            None,
            "temps-email-inbound",
        );
        let mut loader = aws_config::defaults(BehaviorVersion::latest())
            .region(aws_config::Region::new(region.to_string()))
            .credentials_provider(creds)
            .timeout_config(sdk_timeouts());
        if let Some(endpoint) = &credentials.endpoint_url {
            loader = loader.endpoint_url(endpoint);
        }
        let config = loader.load().await;
        // A custom endpoint (LocalStack, MinIO-style gateways) is addressed by
        // IP or a single host name, so buckets must be in the path.
        let s3_config = aws_sdk_s3::config::Builder::from(&config)
            .force_path_style(credentials.endpoint_url.is_some())
            .build();
        Self {
            ses: aws_sdk_ses::Client::new(&config),
            sesv2: aws_sdk_sesv2::Client::new(&config),
            s3: aws_sdk_s3::Client::from_conf(s3_config),
            sns: aws_sdk_sns::Client::new(&config),
            sts: aws_sdk_sts::Client::new(&config),
            region: region.to_string(),
        }
    }
}

/// Per-attempt limit on one AWS call. The SDK's defaults bound only the
/// connection, so a service that accepts the connection and never answers
/// would hold whatever the caller holds (setup keeps the domain row locked
/// while it changes the bucket's expiration) indefinitely.
const CALL_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(20);
/// Limit on one AWS call including the SDK's retries.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Limit on reading an object's body once S3 answered: 40 MB (SES' limit)
/// takes seconds on any link that can receive mail.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(120);

fn sdk_timeouts() -> aws_config::timeout::TimeoutConfig {
    aws_config::timeout::TimeoutConfig::builder()
        .operation_attempt_timeout(CALL_ATTEMPT_TIMEOUT)
        .operation_timeout(CALL_TIMEOUT)
        .build()
}

/// Where an object's body comes from, chunk by chunk.
trait BodyChunks {
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, String>;
}

impl BodyChunks for aws_sdk_s3::primitives::ByteStream {
    async fn next_chunk(&mut self) -> Result<Option<Bytes>, String> {
        self.try_next().await.map_err(|e| e.to_string())
    }
}

/// Read a whole object body, at most `max_bytes`, within `deadline`.
async fn read_body(
    mut body: impl BodyChunks,
    deadline: Duration,
    max_bytes: u64,
    bucket: &str,
    key: &str,
) -> Result<Bytes, AwsCallError> {
    let too_large = || {
        AwsCallError::new(
            "s3:GetObject",
            Some("TooLarge"),
            format!("object s3://{bucket}/{key} is larger than the {max_bytes}-byte limit"),
        )
    };
    let read = async {
        let mut buffer = bytes::BytesMut::new();
        while let Some(chunk) = body
            .next_chunk()
            .await
            .map_err(|e| AwsCallError::new("s3:GetObject", None, e))?
        {
            if (buffer.len() + chunk.len()) as u64 > max_bytes {
                return Err(too_large());
            }
            buffer.extend_from_slice(&chunk);
        }
        Ok(buffer.freeze())
    };
    tokio::time::timeout(deadline, read).await.map_err(|_| {
        AwsCallError::new(
            "s3:GetObject",
            Some("Timeout"),
            format!(
                "reading s3://{bucket}/{key} took longer than {} seconds",
                deadline.as_secs()
            ),
        )
    })?
}

fn rule_set_created_at(
    meta: &aws_sdk_ses::types::ReceiptRuleSetMetadata,
) -> Option<chrono::DateTime<chrono::Utc>> {
    let millis = meta.created_timestamp()?.to_millis().ok()?;
    chrono::DateTime::from_timestamp_millis(millis)
}

fn rule_summary(rule: &aws_sdk_ses::types::ReceiptRule) -> ReceiptRuleSummary {
    let mut s3_actions = Vec::new();
    let mut action_kinds = Vec::new();
    for action in rule.actions() {
        if let Some(s3) = action.s3_action() {
            action_kinds.push("S3".to_string());
            s3_actions.push(S3ActionSummary {
                bucket: s3.bucket_name().to_string(),
                object_key_prefix: s3.object_key_prefix().map(str::to_string),
                topic_arn: s3.topic_arn().map(str::to_string),
            });
        } else if action.lambda_action().is_some() {
            action_kinds.push("Lambda".to_string());
        } else if action.sns_action().is_some() {
            action_kinds.push("SNS".to_string());
        } else if action.stop_action().is_some() {
            action_kinds.push("Stop".to_string());
        } else if action.bounce_action().is_some() {
            action_kinds.push("Bounce".to_string());
        } else if action.workmail_action().is_some() {
            action_kinds.push("WorkMail".to_string());
        } else if action.add_header_action().is_some() {
            action_kinds.push("AddHeader".to_string());
        } else {
            action_kinds.push("Other".to_string());
        }
    }
    ReceiptRuleSummary {
        name: rule.name().to_string(),
        enabled: rule.enabled(),
        recipients: rule.recipients().to_vec(),
        s3_actions,
        action_kinds,
    }
}

fn build_rule(spec: &RuleSpec) -> Result<aws_sdk_ses::types::ReceiptRule, AwsCallError> {
    use aws_sdk_ses::types::{ReceiptAction, ReceiptRule, S3Action, TlsPolicy};
    let s3 = S3Action::builder()
        .bucket_name(&spec.bucket)
        .object_key_prefix(&spec.object_key_prefix)
        .topic_arn(&spec.topic_arn)
        .build()
        .map_err(|e| AwsCallError::new("BuildReceiptRule", None, e.to_string()))?;
    ReceiptRule::builder()
        .name(&spec.name)
        .enabled(true)
        // Optional rather than Require: requiring TLS makes SES reject mail
        // from the (few) senders that still deliver in clear text, which the
        // user would only learn about from those senders' bounces.
        .tls_policy(TlsPolicy::Optional)
        .scan_enabled(true)
        .recipients(&spec.domain)
        .actions(ReceiptAction::builder().s3_action(s3).build())
        .build()
        .map_err(|e| AwsCallError::new("BuildReceiptRule", None, e.to_string()))
}

#[async_trait]
impl InboundAws for SdkInboundAws {
    async fn account_id(&self) -> Result<String, AwsCallError> {
        let out = self
            .sts
            .get_caller_identity()
            .send()
            .await
            .map_err(|e| sdk_error("sts:GetCallerIdentity", e))?;
        out.account().map(str::to_string).ok_or_else(|| {
            AwsCallError::new("sts:GetCallerIdentity", None, "AWS returned no account ID")
        })
    }

    async fn active_rule_set(&self) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        let out = self
            .ses
            .describe_active_receipt_rule_set()
            .send()
            .await
            .map_err(|e| sdk_error("ses:DescribeActiveReceiptRuleSet", e))?;
        Ok(out.metadata().and_then(|meta| {
            meta.name().map(|name| ActiveRuleSet {
                name: name.to_string(),
                created_at: rule_set_created_at(meta),
                rules: out.rules().iter().map(rule_summary).collect(),
            })
        }))
    }

    async fn create_rule_set(&self, name: &str) -> Result<bool, AwsCallError> {
        // One attempt only: a retry after a first attempt that reached SES
        // but whose answer was lost would get "already exists" for the set
        // this call created, and setup would take Temps' own set for
        // someone else's. With one attempt, "already exists" means the set
        // was there before the call, and a lost answer is a timeout with no
        // error code, which keeps setup's claim on the set.
        match self
            .ses
            .create_receipt_rule_set()
            .rule_set_name(name)
            .customize()
            .config_override(
                aws_sdk_ses::config::Builder::default()
                    .retry_config(aws_sdk_ses::config::retry::RetryConfig::disabled()),
            )
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) => {
                let error = sdk_error("ses:CreateReceiptRuleSet", e);
                if error.has_code(ALREADY_EXISTS) {
                    Ok(false)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn activate_rule_set(&self, name: &str) -> Result<(), AwsCallError> {
        self.ses
            .set_active_receipt_rule_set()
            .rule_set_name(name)
            .send()
            .await
            .map_err(|e| sdk_error("ses:SetActiveReceiptRuleSet", e))?;
        Ok(())
    }

    async fn describe_rule_set(&self, name: &str) -> Result<Option<ActiveRuleSet>, AwsCallError> {
        match self
            .ses
            .describe_receipt_rule_set()
            .rule_set_name(name)
            .send()
            .await
        {
            Ok(out) => Ok(Some(ActiveRuleSet {
                name: name.to_string(),
                created_at: out.metadata().and_then(rule_set_created_at),
                rules: out.rules().iter().map(rule_summary).collect(),
            })),
            Err(e) => {
                let error = sdk_error("ses:DescribeReceiptRuleSet", e);
                if error.has_code(&["RuleSetDoesNotExist", "RuleSetDoesNotExistException"]) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn describe_rule(
        &self,
        rule_set: &str,
        rule_name: &str,
    ) -> Result<Option<ReceiptRuleSummary>, AwsCallError> {
        match self
            .ses
            .describe_receipt_rule()
            .rule_set_name(rule_set)
            .rule_name(rule_name)
            .send()
            .await
        {
            Ok(out) => Ok(out.rule().map(rule_summary)),
            Err(e) => {
                let error = sdk_error("ses:DescribeReceiptRule", e);
                if error.has_code(&["RuleDoesNotExist", "RuleDoesNotExistException"]) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn put_rule(&self, rule_set: &str, rule: &RuleSpec) -> Result<(), AwsCallError> {
        let built = build_rule(rule)?;
        // Look the rule up by name first: SES refuses a second rule with the
        // same name, but some SES-compatible endpoints only refuse an
        // identical one and would append a duplicate.
        if self.describe_rule(rule_set, &rule.name).await?.is_none() {
            match self
                .ses
                .create_receipt_rule()
                .rule_set_name(rule_set)
                .rule(built.clone())
                .send()
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) => {
                    // Created concurrently since the lookup: update it.
                    let error = sdk_error("ses:CreateReceiptRule", e);
                    if !error.has_code(ALREADY_EXISTS) {
                        return Err(error);
                    }
                }
            }
        }
        self.ses
            .update_receipt_rule()
            .rule_set_name(rule_set)
            .rule(built)
            .send()
            .await
            .map_err(|e| sdk_error("ses:UpdateReceiptRule", e))?;
        Ok(())
    }

    async fn delete_rule(&self, rule_set: &str, rule_name: &str) -> Result<(), AwsCallError> {
        self.ses
            .delete_receipt_rule()
            .rule_set_name(rule_set)
            .rule_name(rule_name)
            .send()
            .await
            .map_err(|e| sdk_error("ses:DeleteReceiptRule", e))?;
        Ok(())
    }

    async fn ensure_bucket(&self, bucket: &str) -> Result<(), AwsCallError> {
        use aws_sdk_s3::types::{BucketLocationConstraint, CreateBucketConfiguration};
        let mut request = self.s3.create_bucket().bucket(bucket);
        // us-east-1 is the default location and must not be named.
        if self.region != "us-east-1" {
            request = request.create_bucket_configuration(
                CreateBucketConfiguration::builder()
                    .location_constraint(BucketLocationConstraint::from(self.region.as_str()))
                    .build(),
            );
        }
        match request.send().await {
            Ok(_) => Ok(()),
            Err(e) => {
                let error = sdk_error("s3:CreateBucket", e);
                if error.has_code(&["BucketAlreadyOwnedByYou"]) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn put_bucket_policy(&self, bucket: &str, policy: &str) -> Result<(), AwsCallError> {
        self.s3
            .put_bucket_policy()
            .bucket(bucket)
            .policy(policy)
            .send()
            .await
            .map_err(|e| sdk_error("s3:PutBucketPolicy", e))?;
        Ok(())
    }

    async fn bucket_policy(&self, bucket: &str) -> Result<Option<String>, AwsCallError> {
        match self.s3.get_bucket_policy().bucket(bucket).send().await {
            Ok(out) => Ok(out.policy().map(str::to_string)),
            Err(e) => {
                let error = sdk_error("s3:GetBucketPolicy", e);
                if error.has_code(&["NoSuchBucketPolicy"]) {
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn put_bucket_expiration(&self, bucket: &str, days: i32) -> Result<(), AwsCallError> {
        use aws_sdk_s3::types::{
            BucketLifecycleConfiguration, ExpirationStatus, LifecycleExpiration, LifecycleRule,
            LifecycleRuleFilter,
        };
        let rule = LifecycleRule::builder()
            .id("temps-inbound-retention")
            .status(ExpirationStatus::Enabled)
            .filter(LifecycleRuleFilter::builder().prefix("").build())
            .expiration(LifecycleExpiration::builder().days(days).build())
            .build()
            .map_err(|e| AwsCallError::new("s3:PutLifecycleConfiguration", None, e.to_string()))?;
        let configuration = BucketLifecycleConfiguration::builder()
            .rules(rule)
            .build()
            .map_err(|e| AwsCallError::new("s3:PutLifecycleConfiguration", None, e.to_string()))?;
        self.s3
            .put_bucket_lifecycle_configuration()
            .bucket(bucket)
            .lifecycle_configuration(configuration)
            .send()
            .await
            .map_err(|e| sdk_error("s3:PutLifecycleConfiguration", e))?;
        Ok(())
    }

    async fn get_object(
        &self,
        bucket: &str,
        key: &str,
        max_bytes: u64,
    ) -> Result<Bytes, AwsCallError> {
        let out = self
            .s3
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| sdk_error("s3:GetObject", e))?;
        if out
            .content_length()
            .is_some_and(|length| length > 0 && length as u64 > max_bytes)
        {
            return Err(AwsCallError::new(
                "s3:GetObject",
                Some("TooLarge"),
                format!("object s3://{bucket}/{key} is larger than the {max_bytes}-byte limit"),
            ));
        }
        // The SDK's timeouts end when the response headers arrive; the body
        // gets its own deadline, so a body that trickles or stalls fails the
        // pass instead of holding the single ingest worker.
        read_body(out.body, BODY_READ_TIMEOUT, max_bytes, bucket, key).await
    }

    async fn delete_object(&self, bucket: &str, key: &str) -> Result<(), AwsCallError> {
        self.s3
            .delete_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| sdk_error("s3:DeleteObject", e))?;
        Ok(())
    }

    async fn list_objects_after(
        &self,
        bucket: &str,
        prefix: &str,
        after: Option<&str>,
        limit: i32,
    ) -> Result<ObjectPage, AwsCallError> {
        let out = self
            .s3
            .list_objects_v2()
            .bucket(bucket)
            .prefix(prefix)
            .set_start_after(after.map(str::to_string))
            .max_keys(limit)
            .send()
            .await
            .map_err(|e| sdk_error("s3:ListBucket", e))?;
        Ok(ObjectPage {
            more: out.is_truncated().unwrap_or(false),
            objects: out
                .contents()
                .iter()
                .filter_map(|object| {
                    object.key().map(|key| ObjectSummary {
                        key: key.to_string(),
                        last_modified_unix: object.last_modified().map(|t| t.secs()),
                    })
                })
                .collect(),
        })
    }

    async fn create_topic(&self, name: &str) -> Result<String, AwsCallError> {
        let out = self
            .sns
            .create_topic()
            .name(name)
            .send()
            .await
            .map_err(|e| sdk_error("sns:CreateTopic", e))?;
        out.topic_arn()
            .map(str::to_string)
            .ok_or_else(|| AwsCallError::new("sns:CreateTopic", None, "AWS returned no topic ARN"))
    }

    async fn set_topic_policy(&self, topic_arn: &str, policy: &str) -> Result<(), AwsCallError> {
        self.sns
            .set_topic_attributes()
            .topic_arn(topic_arn)
            .attribute_name("Policy")
            .attribute_value(policy)
            .send()
            .await
            .map_err(|e| sdk_error("sns:SetTopicAttributes", e))?;
        Ok(())
    }

    async fn subscribe(
        &self,
        topic_arn: &str,
        protocol: &str,
        endpoint: &str,
    ) -> Result<(), AwsCallError> {
        self.sns
            .subscribe()
            .topic_arn(topic_arn)
            .protocol(protocol)
            .endpoint(endpoint)
            .send()
            .await
            .map_err(|e| sdk_error("sns:Subscribe", e))?;
        Ok(())
    }

    async fn subscription_state(
        &self,
        topic_arn: &str,
        endpoint: &str,
    ) -> Result<SubscriptionState, AwsCallError> {
        let out = self
            .sns
            .list_subscriptions_by_topic()
            .topic_arn(topic_arn)
            .send()
            .await
            .map_err(|e| sdk_error("sns:ListSubscriptionsByTopic", e))?;
        let mut state = SubscriptionState::Missing;
        for subscription in out.subscriptions() {
            if subscription.endpoint() != Some(endpoint) {
                continue;
            }
            match subscription.subscription_arn() {
                Some("PendingConfirmation") | None => {
                    state = SubscriptionState::PendingConfirmation;
                }
                Some(_) => return Ok(SubscriptionState::Confirmed),
            }
        }
        Ok(state)
    }

    async fn ses_account(&self) -> Result<SesAccountState, AwsCallError> {
        let out = self
            .sesv2
            .get_account()
            .send()
            .await
            .map_err(|e| sdk_error("ses:GetAccount", e))?;
        Ok(SesAccountState {
            production_access: out.production_access_enabled(),
            max_24_hour_send: out.send_quota().map(|q| q.max24_hour_send()),
            sent_last_24_hours: out.send_quota().map(|q| q.sent_last24_hours()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answer every HTTP request with a retryable SES error, counting them.
    async fn failing_endpoint() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 4096];
                    // Read headers and the form body (Content-Length).
                    loop {
                        let Ok(n) = socket.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        request.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&request).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    k.eq_ignore_ascii_case("content-length")
                                        .then(|| v.trim().parse::<usize>().ok())?
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break;
                            }
                        }
                    }
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let body = "<ErrorResponse><Error><Type>Receiver</Type>\
                                <Code>ServiceUnavailable</Code><Message>try again</Message>\
                                </Error><RequestId>r</RequestId></ErrorResponse>";
                    let response = format!(
                        "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/xml\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (format!("http://{address}"), count)
    }

    #[tokio::test]
    async fn creating_a_rule_set_is_never_retried() {
        let (endpoint, requests) = failing_endpoint().await;
        let aws = SdkInboundAws::new(
            &SesCredentials {
                access_key_id: "test".into(),
                secret_access_key: "test".into(),
                endpoint_url: Some(endpoint),
            },
            "us-east-1",
        )
        .await;

        // The same answer to a call that is retried: the SDK tries again.
        aws.activate_rule_set("temps-inbound").await.unwrap_err();
        let retried = requests.swap(0, std::sync::atomic::Ordering::SeqCst);
        assert!(
            retried > 1,
            "the endpoint does not provoke retries: {retried}"
        );

        let error = aws.create_rule_set("temps-inbound").await.unwrap_err();
        assert_eq!(error.code.as_deref(), Some("ServiceUnavailable"), "{error}");
        assert_eq!(requests.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn access_denied_is_recognised_by_code_and_message() {
        assert!(
            AwsCallError::new("s3:CreateBucket", Some("AccessDenied"), "nope").is_access_denied()
        );
        assert!(AwsCallError::new(
            "sns:CreateTopic",
            Some("AuthorizationError"),
            "User is not authorized"
        )
        .is_access_denied());
        assert!(AwsCallError::new(
            "ses:CreateReceiptRule",
            None,
            "user/x is not authorized to perform: ses:CreateReceiptRule"
        )
        .is_access_denied());
        assert!(
            !AwsCallError::new("s3:CreateBucket", Some("BucketAlreadyExists"), "taken")
                .is_access_denied()
        );
    }

    #[test]
    fn display_keeps_operation_code_and_message() {
        let error = AwsCallError::new("sns:Subscribe", Some("InvalidParameter"), "bad endpoint");
        assert_eq!(
            error.to_string(),
            "sns:Subscribe failed (InvalidParameter): bad endpoint"
        );
    }

    #[test]
    fn rule_is_a_catch_all_for_the_domain_with_scanning_on() {
        let rule = build_rule(&RuleSpec {
            name: "temps-inbound-7".into(),
            domain: "in.example.com".into(),
            bucket: "temps-inbound-123456789012-us-east-1".into(),
            object_key_prefix: "in.example.com/".into(),
            topic_arn: "arn:aws:sns:us-east-1:123456789012:temps-email-inbound-7".into(),
        })
        .unwrap();
        assert_eq!(rule.recipients(), ["in.example.com"]);
        assert!(rule.enabled());
        assert!(rule.scan_enabled());
        let summary = rule_summary(&rule);
        assert_eq!(summary.action_kinds, ["S3"]);
        assert_eq!(
            summary.s3_actions[0].topic_arn.as_deref(),
            Some("arn:aws:sns:us-east-1:123456789012:temps-email-inbound-7")
        );
    }

    /// A body that sends one chunk and then nothing.
    struct Stalls(bool);

    impl BodyChunks for Stalls {
        async fn next_chunk(&mut self) -> Result<Option<Bytes>, String> {
            if !self.0 {
                self.0 = true;
                return Ok(Some(Bytes::from_static(b"Subject: hi\r\n")));
            }
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn a_body_that_stalls_fails_within_the_deadline() {
        let error = read_body(Stalls(false), Duration::from_millis(50), 1024, "b", "k")
            .await
            .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("Timeout"));
        assert!(error.to_string().contains("s3://b/k"), "{error}");
    }
}
