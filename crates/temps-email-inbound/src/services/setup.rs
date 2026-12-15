// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Guided setup of a receiving domain.
//!
//! [`SetupService::plan`] only reads: it lists every AWS change setup would
//! make and anything that blocks it. [`SetupService::apply`] makes those
//! changes, persisting each result before the next step so a failed run
//! shows the step and can simply be retried.
//!
//! AWS allows one active receipt rule set per account and region. Temps
//! creates and activates its own set only when none is active. When the
//! user already has one, Temps never modifies it: setup stops at
//! `awaiting_rule` and returns the exact rule for the user to add, and a
//! later run (the console's "Check again") finds it and completes.

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, QueryFilter,
};
use temps_email::{EmailProviderType, ProviderService};
use temps_entities::{email_domains, email_inbound_domains, email_providers};
use tracing::{info, warn};

use super::{
    is_active, ses_inbound_mx_host, status, unreachable_reason, AwsFactory, MxResolver,
    ResourceNames, OBJECT_PREFIX, TEMPS_RULE_SET,
};
use crate::aws::{ActiveRuleSet, InboundAws, ReceiptRuleSummary, RuleSpec};
use crate::error::InboundError;

/// Default days to keep received mail.
pub const DEFAULT_RETENTION_DAYS: i32 = 30;

/// One AWS or DNS change setup makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedChange {
    /// What kind of resource: `S3 bucket`, `SNS topic`, `Receipt rule`...
    pub resource: String,
    pub name: String,
    /// What setup does to it, in one sentence.
    pub action: String,
}

/// What setup does about the account's receipt rule set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleSetPlan {
    /// No set is active: Temps creates `temps-inbound` and activates it.
    CreateAndActivate { name: String },
    /// Temps' own set is active: the rule is added to it.
    AddToTempsSet { name: String },
    /// The user's set is active. Temps will not modify it; the user adds
    /// the rule. `rule_present` is whether it is already there.
    UserOwned {
        name: String,
        rules: Vec<ReceiptRuleSummary>,
        rule_present: bool,
    },
    /// The active set could not be read (see the plan's blockers).
    Unknown,
}

#[derive(Debug, Clone)]
pub struct SetupPlan {
    pub email_domain_id: i32,
    pub domain: String,
    pub provider_id: i32,
    pub region: String,
    pub webhook_url: String,
    pub bucket: Option<String>,
    pub topic_name: String,
    pub rule_name: String,
    pub rule_set: RuleSetPlan,
    pub changes: Vec<PlannedChange>,
    pub mx_host: String,
    pub current_mx: Vec<String>,
    /// Problems that stop setup, each with its fix.
    pub blockers: Vec<String>,
    /// Problems that do not stop setup.
    pub warnings: Vec<String>,
    pub iam_policy: String,
    pub existing: Option<email_inbound_domains::Model>,
}

/// The rule for the user to add to their own active rule set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualRule {
    pub rule_set_name: String,
    pub rule_name: String,
    pub recipient: String,
    pub bucket: String,
    pub object_key_prefix: String,
    pub topic_arn: String,
    /// The same rule as an AWS CLI command.
    pub cli_command: String,
}

#[derive(Debug, Clone)]
pub struct SetupOutcome {
    pub domain: email_inbound_domains::Model,
    /// Set when the user must add the rule to their own rule set.
    pub manual_rule: Option<ManualRule>,
}

pub struct SetupService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
    mx: Arc<dyn MxResolver>,
}

struct Context {
    email_domain: email_domains::Model,
    provider: email_providers::Model,
    domain: String,
}

impl SetupService {
    pub fn new(
        db: Arc<DatabaseConnection>,
        provider_service: Arc<ProviderService>,
        aws: Arc<dyn AwsFactory>,
        mx: Arc<dyn MxResolver>,
    ) -> Self {
        Self {
            db,
            provider_service,
            aws,
            mx,
        }
    }

    async fn context(&self, email_domain_id: i32) -> Result<Context, InboundError> {
        let email_domain = email_domains::Entity::find_by_id(email_domain_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::EmailDomainNotFound {
                domain_id: email_domain_id,
            })?;
        let provider = self
            .provider_service
            .get(email_domain.provider_id)
            .await
            .map_err(|_| InboundError::ProviderNotFound {
                provider_id: email_domain.provider_id,
            })?;
        let domain = email_domain.domain.trim().to_ascii_lowercase();
        Ok(Context {
            email_domain,
            provider,
            domain,
        })
    }

    /// Problems with the provider or domain that block setup.
    fn precondition_blockers(ctx: &Context) -> Vec<String> {
        let mut blockers = Vec::new();
        let is_ses = EmailProviderType::from_str(&ctx.provider.provider_type)
            .map(|t| t == EmailProviderType::Ses)
            .unwrap_or(false);
        if !is_ses {
            blockers.push(format!(
                "'{}' sends through provider {} ({}). Receiving needs an AWS SES provider; add one \
                 under Email › Providers and register the domain with it",
                ctx.domain, ctx.provider.id, ctx.provider.provider_type
            ));
        }
        if !ctx.provider.is_active {
            blockers.push(format!(
                "Provider {} is deactivated. Activate it under Email › Providers",
                ctx.provider.id
            ));
        }
        if ctx.email_domain.status != "verified" {
            blockers.push(format!(
                "'{}' is not verified yet (status: {}). Add its DNS records and verify it under \
                 Email › Domains first",
                ctx.domain, ctx.email_domain.status
            ));
        }
        blockers
    }

    /// Read-only: what setup would change, and what blocks it.
    pub async fn plan(
        &self,
        email_domain_id: i32,
        webhook_url: &str,
    ) -> Result<SetupPlan, InboundError> {
        let ctx = self.context(email_domain_id).await?;
        let names = ResourceNames::for_domain(email_domain_id);
        let existing = email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::DomainId.eq(email_domain_id))
            .one(self.db.as_ref())
            .await?;
        let mx_host = ses_inbound_mx_host(&ctx.provider.region);

        let mut blockers = Self::precondition_blockers(&ctx);
        let mut warnings = Vec::new();
        if let Some(reason) = unreachable_reason(webhook_url) {
            blockers.push(reason);
        }

        let current_mx = match self.mx.mx_hosts(&ctx.domain).await {
            Ok(hosts) => hosts,
            Err(error) => {
                warnings.push(format!(
                    "Could not look up the MX records of '{}' ({error}); setup continues, and \
                     the health check verifies MX once it is set",
                    ctx.domain
                ));
                Vec::new()
            }
        };
        if let Some(first) = current_mx.first() {
            if !first.eq_ignore_ascii_case(&mx_host) {
                blockers.push(format!(
                    "'{}' already receives mail at {}. An SES MX record would take that mail \
                     away; receive on a subdomain instead (for example in.{}), registered and \
                     verified under Email › Domains",
                    ctx.domain,
                    current_mx.join(", "),
                    ctx.domain
                ));
            }
        }

        let mut bucket = existing.as_ref().and_then(|row| row.bucket.clone());
        let mut rule_set = RuleSetPlan::Unknown;
        let mut changes = Vec::new();

        // AWS reads only make sense against an SES provider.
        if blockers
            .iter()
            .all(|b| !b.contains("needs an AWS SES provider"))
        {
            let aws = self.aws.for_provider(&ctx.provider).await?;
            match aws.account_id().await {
                Ok(account) => {
                    bucket.get_or_insert_with(|| {
                        ResourceNames::bucket(&account, &ctx.provider.region, email_domain_id)
                    });
                }
                Err(error) => blockers.push(format!(
                    "Could not read the AWS account of provider {}: {error}",
                    ctx.provider.id
                )),
            }
            match aws.active_rule_set().await {
                Ok(active) => {
                    rule_set = rule_set_plan(active, &ctx.domain, existing.as_ref(), &names.rule);
                }
                Err(error) => blockers.push(region_cannot_receive(&ctx.provider.region, &error)),
            }
        }

        let bucket_label = bucket
            .clone()
            .unwrap_or_else(|| "temps-inbound-<account>-<region>-<id>".to_string());
        changes.push(PlannedChange {
            resource: "SNS topic".into(),
            name: names.topic.clone(),
            action: "Create the topic SES notifies for each received message, allow SES to \
                     publish to it, and subscribe this instance's webhook"
                .into(),
        });
        changes.push(PlannedChange {
            resource: "S3 bucket".into(),
            name: bucket_label,
            action: "Create a private bucket that only SES in this account may write to, \
                     expiring messages after the retention period"
                .into(),
        });
        match &rule_set {
            RuleSetPlan::CreateAndActivate { name } => {
                changes.push(PlannedChange {
                    resource: "Receipt rule set".into(),
                    name: name.clone(),
                    action: "No rule set is active in this region: create this one and \
                             activate it"
                        .into(),
                });
                changes.push(rule_change(&names.rule, &ctx.domain, name));
            }
            RuleSetPlan::AddToTempsSet { name } => {
                changes.push(rule_change(&names.rule, &ctx.domain, name));
            }
            RuleSetPlan::UserOwned {
                name, rule_present, ..
            } => {
                if !rule_present {
                    warnings.push(format!(
                        "The active rule set '{name}' belongs to you, so Temps will not change \
                         it. Setup creates the bucket and topic, then shows the rule to add to \
                         '{name}' yourself"
                    ));
                }
            }
            RuleSetPlan::Unknown => {}
        }
        if !current_mx
            .first()
            .is_some_and(|first| first.eq_ignore_ascii_case(&mx_host))
        {
            changes.push(PlannedChange {
                resource: "DNS record (you add it)".into(),
                name: format!("{} MX 10 {mx_host}", ctx.domain),
                action: "Routes the domain's mail to SES. Add it at your DNS provider; the \
                         health check confirms it"
                    .into(),
            });
        }

        Ok(SetupPlan {
            email_domain_id,
            domain: ctx.domain.clone(),
            provider_id: ctx.provider.id,
            region: ctx.provider.region.clone(),
            webhook_url: webhook_url.to_string(),
            bucket,
            topic_name: names.topic,
            rule_name: names.rule,
            rule_set,
            changes,
            mx_host,
            current_mx,
            blockers,
            warnings,
            iam_policy: IAM_POLICY.to_string(),
            existing,
        })
    }

    /// Make the planned changes. Refuses while the plan has blockers.
    pub async fn apply(
        &self,
        email_domain_id: i32,
        retention_days: Option<i32>,
        webhook_url: &str,
    ) -> Result<SetupOutcome, InboundError> {
        if let Some(days) = retention_days {
            if !(1..=365).contains(&days) {
                return Err(InboundError::Validation {
                    field: "retention_days",
                    reason: format!("{days} is outside 1-365"),
                });
            }
        }
        let plan = self.plan(email_domain_id, webhook_url).await?;
        if !plan.blockers.is_empty() {
            return Err(InboundError::Precondition {
                domain: plan.domain,
                reason: plan.blockers.join("; "),
            });
        }
        if let Some(other) = email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::Domain.eq(plan.domain.clone()))
            .filter(email_inbound_domains::Column::DomainId.ne(email_domain_id))
            .one(self.db.as_ref())
            .await?
        {
            return Err(InboundError::DomainAlreadyReceiving {
                domain: plan.domain,
                existing_id: other.id,
            });
        }

        let ctx = self.context(email_domain_id).await?;
        let aws = self.aws.for_provider(&ctx.provider).await?;
        let names = ResourceNames::for_domain(email_domain_id);

        // Record the attempt first so a failure is visible on the row.
        let row = match plan.existing {
            Some(row) => {
                let mut active = row.into_active_model();
                if let Some(days) = retention_days {
                    active.retention_days = Set(days);
                }
                active.provider_id = Set(ctx.provider.id);
                active.region = Set(ctx.provider.region.clone());
                active.last_error = Set(None);
                active.update(self.db.as_ref()).await?
            }
            None => {
                email_inbound_domains::ActiveModel {
                    provider_id: Set(ctx.provider.id),
                    domain_id: Set(email_domain_id),
                    domain: Set(ctx.domain.clone()),
                    region: Set(ctx.provider.region.clone()),
                    status: Set(status::PENDING.to_string()),
                    rule_name: Set(names.rule.clone()),
                    retention_days: Set(retention_days.unwrap_or(DEFAULT_RETENTION_DAYS)),
                    ..Default::default()
                }
                .insert(self.db.as_ref())
                .await?
            }
        };

        match self
            .run_steps(aws.as_ref(), row.clone(), &ctx, &names, webhook_url)
            .await
        {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                warn!(
                    inbound_domain_id = row.id,
                    domain = %ctx.domain,
                    %error,
                    "Receiving setup failed"
                );
                let mut active = row.into_active_model();
                active.last_error = Set(Some(error.to_string()));
                if let Err(db_error) = active.update(self.db.as_ref()).await {
                    warn!(%db_error, "Failed to record the receiving setup error");
                }
                Err(error)
            }
        }
    }

    async fn run_steps(
        &self,
        aws: &dyn InboundAws,
        row: email_inbound_domains::Model,
        ctx: &Context,
        names: &ResourceNames,
        webhook_url: &str,
    ) -> Result<SetupOutcome, InboundError> {
        let domain = ctx.domain.as_str();
        let region = ctx.provider.region.as_str();
        let account = aws
            .account_id()
            .await
            .map_err(|e| InboundError::aws("read the AWS account", domain, e))?;

        // 1. Topic: create it, let SES publish, store its ARN *before*
        // subscribing so the confirmation is accepted by the webhook.
        let topic_arn = aws
            .create_topic(&names.topic)
            .await
            .map_err(|e| InboundError::aws("create the SNS topic", domain, e))?;
        aws.set_topic_policy(&topic_arn, &topic_policy(&topic_arn, &account))
            .await
            .map_err(|e| InboundError::aws("allow SES to publish to the SNS topic", domain, e))?;
        let mut active = row.into_active_model();
        let topic_changed = active.topic_arn.as_ref().as_deref() != Some(topic_arn.as_str());
        active.topic_arn = Set(Some(topic_arn.clone()));
        if topic_changed {
            active.subscription_confirmed_at = Set(None);
        }
        let row = active.update(self.db.as_ref()).await?;
        aws.subscribe(&topic_arn, "https", webhook_url)
            .await
            .map_err(|e| InboundError::aws("subscribe the webhook to the SNS topic", domain, e))?;

        // 2. Bucket only SES (in this account) can write to.
        let bucket = row
            .bucket
            .clone()
            .unwrap_or_else(|| ResourceNames::bucket(&account, region, row.domain_id));
        aws.ensure_bucket(&bucket)
            .await
            .map_err(|e| InboundError::aws("create the S3 bucket", domain, e))?;
        aws.put_bucket_policy(&bucket, &bucket_policy(&bucket, &account))
            .await
            .map_err(|e| InboundError::aws("allow SES to write to the S3 bucket", domain, e))?;
        aws.put_bucket_expiration(&bucket, row.retention_days)
            .await
            .map_err(|e| InboundError::aws("set the S3 bucket expiration", domain, e))?;
        let mut active = row.into_active_model();
        active.bucket = Set(Some(bucket.clone()));
        let row = active.update(self.db.as_ref()).await?;

        // 3. The receipt rule.
        let spec = RuleSpec {
            name: row.rule_name.clone(),
            domain: domain.to_string(),
            bucket: bucket.clone(),
            object_key_prefix: OBJECT_PREFIX.to_string(),
            topic_arn: topic_arn.clone(),
        };
        let active_set = aws
            .active_rule_set()
            .await
            .map_err(|e| InboundError::aws("read the active receipt rule set", domain, e))?;
        let mut active = row.clone().into_active_model();
        let manual_rule = match active_set {
            None => {
                aws.create_rule_set(TEMPS_RULE_SET)
                    .await
                    .map_err(|e| InboundError::aws("create the receipt rule set", domain, e))?;
                aws.put_rule(TEMPS_RULE_SET, &spec)
                    .await
                    .map_err(|e| InboundError::aws("create the receipt rule", domain, e))?;
                aws.activate_rule_set(TEMPS_RULE_SET)
                    .await
                    .map_err(|e| InboundError::aws("activate the receipt rule set", domain, e))?;
                active.rule_set_name = Set(Some(TEMPS_RULE_SET.to_string()));
                active.rule_set_owned_by_temps = Set(true);
                active.status = Set(status::ACTIVE.to_string());
                None
            }
            Some(set) if set.name == TEMPS_RULE_SET => {
                aws.put_rule(TEMPS_RULE_SET, &spec)
                    .await
                    .map_err(|e| InboundError::aws("create the receipt rule", domain, e))?;
                active.rule_set_name = Set(Some(TEMPS_RULE_SET.to_string()));
                active.rule_set_owned_by_temps = Set(true);
                active.status = Set(status::ACTIVE.to_string());
                None
            }
            Some(set) => {
                let present = set
                    .rules
                    .iter()
                    .any(|rule| rule_matches(rule, domain, &bucket, &topic_arn));
                active.rule_set_name = Set(Some(set.name.clone()));
                active.rule_set_owned_by_temps = Set(false);
                if present {
                    active.status = Set(status::ACTIVE.to_string());
                    None
                } else {
                    active.status = Set(status::AWAITING_RULE.to_string());
                    Some(manual_rule(&set.name, &spec, region))
                }
            }
        };
        active.last_error = Set(None);
        let row = active.update(self.db.as_ref()).await?;
        info!(
            inbound_domain_id = row.id,
            domain,
            status = %row.status,
            rule_set = ?row.rule_set_name,
            "Receiving setup ran"
        );
        Ok(SetupOutcome {
            domain: row,
            manual_rule,
        })
    }

    /// The rule a user must add, for a domain awaiting it.
    pub fn manual_rule_for(domain: &email_inbound_domains::Model) -> Option<ManualRule> {
        if domain.status != status::AWAITING_RULE || domain.rule_set_owned_by_temps {
            return None;
        }
        let spec = RuleSpec {
            name: domain.rule_name.clone(),
            domain: domain.domain.clone(),
            bucket: domain.bucket.clone()?,
            object_key_prefix: OBJECT_PREFIX.to_string(),
            topic_arn: domain.topic_arn.clone()?,
        };
        Some(manual_rule(
            domain.rule_set_name.as_deref()?,
            &spec,
            &domain.region,
        ))
    }

    pub async fn get(&self, id: i32) -> Result<email_inbound_domains::Model, InboundError> {
        email_inbound_domains::Entity::find_by_id(id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::DomainNotFound { id })
    }

    pub async fn list(&self) -> Result<Vec<email_inbound_domains::Model>, InboundError> {
        use sea_orm::QueryOrder;
        Ok(email_inbound_domains::Entity::find()
            .order_by_desc(email_inbound_domains::Column::CreatedAt)
            .all(self.db.as_ref())
            .await?)
    }

    /// Stop receiving on a domain. Removes Temps' rule from a rule set Temps
    /// owns; everything else in AWS (bucket with stored mail, topic, a rule
    /// in the user's own set) is left and listed for the user to remove.
    pub async fn delete(&self, id: i32) -> Result<Vec<String>, InboundError> {
        let row = self.get(id).await?;
        let mut left_in_aws = Vec::new();
        if let Some(rule_set) = row.rule_set_name.clone() {
            if row.rule_set_owned_by_temps {
                let provider = self
                    .provider_service
                    .get(row.provider_id)
                    .await
                    .map_err(|_| InboundError::ProviderNotFound {
                        provider_id: row.provider_id,
                    })?;
                let aws = self.aws.for_provider(&provider).await?;
                if let Err(error) = aws.delete_rule(&rule_set, &row.rule_name).await {
                    warn!(inbound_domain_id = id, %error, "Could not remove Temps' receipt rule");
                    left_in_aws.push(format!(
                        "Receipt rule '{}' in rule set '{rule_set}' (removing it failed: {error})",
                        row.rule_name
                    ));
                }
            } else {
                left_in_aws.push(format!(
                    "Receipt rule '{}' in your rule set '{rule_set}': remove it yourself; Temps \
                     does not change rule sets it did not create",
                    row.rule_name
                ));
            }
        }
        if let Some(bucket) = &row.bucket {
            left_in_aws.push(format!(
                "S3 bucket '{bucket}' with the stored messages (they expire after {} days)",
                row.retention_days
            ));
        }
        if let Some(topic) = &row.topic_arn {
            left_in_aws.push(format!("SNS topic '{topic}'"));
        }
        email_inbound_domains::Entity::delete_by_id(id)
            .exec(self.db.as_ref())
            .await?;
        Ok(left_in_aws)
    }

    pub async fn set_retention(
        &self,
        id: i32,
        retention_days: i32,
    ) -> Result<email_inbound_domains::Model, InboundError> {
        if !(1..=365).contains(&retention_days) {
            return Err(InboundError::Validation {
                field: "retention_days",
                reason: format!("{retention_days} is outside 1-365"),
            });
        }
        let row = self.get(id).await?;
        // The bucket's expiration rule keeps the raw messages as long as
        // the rows; change it first so the two never disagree.
        if let Some(bucket) = &row.bucket {
            let provider = self
                .provider_service
                .get(row.provider_id)
                .await
                .map_err(|_| InboundError::ProviderNotFound {
                    provider_id: row.provider_id,
                })?;
            let aws = self.aws.for_provider(&provider).await?;
            aws.put_bucket_expiration(bucket, retention_days)
                .await
                .map_err(|e| InboundError::aws("set the S3 bucket expiration", &row.domain, e))?;
        }
        let mut active = row.into_active_model();
        active.retention_days = Set(retention_days);
        Ok(active.update(self.db.as_ref()).await?)
    }

    /// The receiving domain bound to an SNS topic, if any.
    pub async fn domain_for_topic(
        &self,
        topic_arn: &str,
    ) -> Result<Option<email_inbound_domains::Model>, InboundError> {
        Ok(email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::TopicArn.eq(topic_arn))
            .one(self.db.as_ref())
            .await?)
    }

    pub async fn mark_subscription_confirmed(&self, topic_arn: &str) -> Result<(), InboundError> {
        if let Some(row) = self.domain_for_topic(topic_arn).await? {
            let mut active = row.into_active_model();
            active.subscription_confirmed_at = Set(Some(chrono::Utc::now()));
            active.update(self.db.as_ref()).await?;
        }
        Ok(())
    }

    /// Whether any receiving domain is set up and active.
    pub async fn any_active(&self) -> Result<bool, InboundError> {
        Ok(self.list().await?.iter().any(is_active))
    }
}

fn region_cannot_receive(region: &str, error: &crate::aws::AwsCallError) -> String {
    if error.is_access_denied() {
        format!(
            "The provider's credentials may not read receipt rules ({error}). Grant \
             ses:DescribeActiveReceiptRuleSet and the other actions in the IAM policy below"
        )
    } else {
        format!(
            "AWS region {region} did not answer receipt-rule calls ({error}). SES receives \
             email only in some regions; add an SES provider in a region that receives email \
             and register the domain with it"
        )
    }
}

fn rule_change(rule: &str, domain: &str, rule_set: &str) -> PlannedChange {
    PlannedChange {
        resource: "Receipt rule".into(),
        name: format!("{rule_set} / {rule}"),
        action: format!(
            "Accept mail for every address @{domain}, scan it for spam and viruses, store it in \
             the bucket and notify the topic"
        ),
    }
}

fn rule_set_plan(
    active: Option<ActiveRuleSet>,
    domain: &str,
    existing: Option<&email_inbound_domains::Model>,
    rule_name: &str,
) -> RuleSetPlan {
    match active {
        None => RuleSetPlan::CreateAndActivate {
            name: TEMPS_RULE_SET.to_string(),
        },
        Some(set) if set.name == TEMPS_RULE_SET => RuleSetPlan::AddToTempsSet { name: set.name },
        Some(set) => {
            let rule_present = set.rules.iter().any(|rule| match existing {
                Some(row) => match (&row.bucket, &row.topic_arn) {
                    (Some(bucket), Some(topic)) => rule_matches(rule, domain, bucket, topic),
                    _ => false,
                },
                None => rule.name == rule_name,
            });
            RuleSetPlan::UserOwned {
                name: set.name,
                rules: set.rules,
                rule_present,
            }
        }
    }
}

/// Whether `rule` delivers `domain`'s mail to Temps' bucket and topic.
pub(crate) fn rule_matches(
    rule: &ReceiptRuleSummary,
    domain: &str,
    bucket: &str,
    topic_arn: &str,
) -> bool {
    rule.enabled
        && rule
            .recipients
            .iter()
            .any(|r| r.eq_ignore_ascii_case(domain))
        && rule
            .s3_actions
            .iter()
            .any(|a| a.bucket == bucket && a.topic_arn.as_deref() == Some(topic_arn))
}

fn manual_rule(rule_set: &str, spec: &RuleSpec, region: &str) -> ManualRule {
    let rule_json = serde_json::json!({
        "Name": spec.name,
        "Enabled": true,
        "TlsPolicy": "Optional",
        "ScanEnabled": true,
        "Recipients": [spec.domain],
        "Actions": [{
            "S3Action": {
                "BucketName": spec.bucket,
                "ObjectKeyPrefix": spec.object_key_prefix,
                "TopicArn": spec.topic_arn,
            }
        }]
    });
    ManualRule {
        rule_set_name: rule_set.to_string(),
        rule_name: spec.name.clone(),
        recipient: spec.domain.clone(),
        bucket: spec.bucket.clone(),
        object_key_prefix: spec.object_key_prefix.clone(),
        topic_arn: spec.topic_arn.clone(),
        cli_command: format!(
            "aws ses create-receipt-rule --region {region} --rule-set-name {rule_set} --rule '{rule_json}'"
        ),
    }
}

fn topic_policy(topic_arn: &str, account: &str) -> String {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "OwnerAccess",
                "Effect": "Allow",
                "Principal": {"AWS": format!("arn:aws:iam::{account}:root")},
                "Action": [
                    "SNS:GetTopicAttributes", "SNS:SetTopicAttributes", "SNS:AddPermission",
                    "SNS:RemovePermission", "SNS:DeleteTopic", "SNS:Subscribe",
                    "SNS:ListSubscriptionsByTopic", "SNS:Publish"
                ],
                "Resource": topic_arn
            },
            {
                "Sid": "AllowSESPublish",
                "Effect": "Allow",
                "Principal": {"Service": "ses.amazonaws.com"},
                "Action": "SNS:Publish",
                "Resource": topic_arn,
                "Condition": {"StringEquals": {"AWS:SourceAccount": account}}
            }
        ]
    })
    .to_string()
}

pub(crate) fn bucket_policy(bucket: &str, account: &str) -> String {
    serde_json::json!({
        "Version": "2012-10-17",
        "Statement": [{
            "Sid": "AllowSESPuts",
            "Effect": "Allow",
            "Principal": {"Service": "ses.amazonaws.com"},
            "Action": "s3:PutObject",
            "Resource": format!("arn:aws:s3:::{bucket}/*"),
            "Condition": {"StringEquals": {"AWS:SourceAccount": account}}
        }]
    })
    .to_string()
}

/// The IAM permissions the provider's credentials need for receiving, in
/// addition to sending.
pub const IAM_POLICY: &str = r#"{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "TempsReceiving",
      "Effect": "Allow",
      "Action": [
        "ses:DescribeActiveReceiptRuleSet",
        "ses:CreateReceiptRuleSet",
        "ses:SetActiveReceiptRuleSet",
        "ses:DescribeReceiptRule",
        "ses:CreateReceiptRule",
        "ses:UpdateReceiptRule",
        "ses:DeleteReceiptRule",
        "ses:GetAccount",
        "s3:CreateBucket",
        "s3:PutBucketPolicy",
        "s3:GetBucketPolicy",
        "s3:PutLifecycleConfiguration",
        "s3:ListBucket",
        "s3:GetObject",
        "s3:DeleteObject",
        "sns:CreateTopic",
        "sns:SetTopicAttributes",
        "sns:Subscribe",
        "sns:ListSubscriptionsByTopic"
      ],
      "Resource": "*"
    }
  ]
}"#;

#[cfg(test)]
mod tests;
