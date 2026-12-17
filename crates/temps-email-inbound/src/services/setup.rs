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
//!
//! "Temps' own set" means a set recorded in `email_inbound_rule_sets` when
//! Temps created it. A set that merely carries the name `temps-inbound`
//! belongs to the user, like any other.

use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait,
    IntoActiveModel, QueryFilter, QuerySelect, TransactionTrait,
};
use temps_email::{EmailProviderType, ProviderService};
use temps_entities::{
    email_domains, email_inbound_domains, email_inbound_rule_sets, email_providers,
};
use tracing::{info, warn};

use super::{
    is_active, ses_inbound_mx_host, status, unreachable_reason, AwsFactory, MxResolver,
    ResourceNames, OBJECT_PREFIX, RULE_NAME_PREFIX, TEMPS_RULE_SET,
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
        let provider =
            crate::services::load_provider(&self.provider_service, email_domain.provider_id)
                .await?;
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
        let names = ResourceNames::for_domain(email_domain_id, &ctx.domain);
        let existing = email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::DomainId.eq(email_domain_id))
            .one(self.db.as_ref())
            .await?;
        let mx_host = ses_inbound_mx_host(&ctx.provider.region);

        let mut blockers = Self::precondition_blockers(&ctx);
        if let Some(reason) = existing
            .as_ref()
            .and_then(|row| moved_reason(row, &ctx.provider))
        {
            blockers.push(reason);
        }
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
            let aws = self
                .aws
                .for_provider(&ctx.provider, &ctx.provider.region)
                .await?;
            let mut temps_set_record = None;
            match aws.account_id().await {
                Ok(account) => {
                    bucket.get_or_insert_with(|| {
                        ResourceNames::bucket(
                            &account,
                            &ctx.provider.region,
                            email_domain_id,
                            &ctx.domain,
                        )
                    });
                    temps_set_record = self
                        .rule_set_record(&account, &ctx.provider.region, TEMPS_RULE_SET)
                        .await?;
                }
                Err(error) => blockers.push(format!(
                    "Could not read the AWS account of provider {}: {error}",
                    ctx.provider.id
                )),
            }
            match aws.active_rule_set().await {
                Ok(active) => {
                    let owns_temps_set = active.as_ref().is_some_and(|set| {
                        set.name == TEMPS_RULE_SET
                            && set_ownership(temps_set_record.as_ref(), set)
                                != SetOwnership::NotTemps
                    });
                    if active.is_none() {
                        // Setup creates Temps' set; a set already there under
                        // that name must be the one Temps made.
                        match aws.describe_rule_set(TEMPS_RULE_SET).await {
                            Ok(Some(set))
                                if set_ownership(temps_set_record.as_ref(), &set)
                                    == SetOwnership::NotTemps =>
                            {
                                blockers.push(not_temps_set_reason(&ctx.provider.region));
                            }
                            Ok(_) => {}
                            Err(error) => warnings.push(format!(
                                "Could not read the receipt rule set '{TEMPS_RULE_SET}' \
                                 ({error}); setup checks it again before creating it"
                            )),
                        }
                    }
                    let (plan, warning) = rule_set_plan(
                        active,
                        owns_temps_set,
                        &ctx.domain,
                        existing.as_ref(),
                        &names.rule,
                        &ctx.provider.region,
                    );
                    rule_set = plan;
                    warnings.extend(warning);
                }
                Err(error) => blockers.push(region_cannot_receive(&ctx.provider.region, &error)),
            }
        }

        let bucket_label = bucket
            .clone()
            .unwrap_or_else(|| "temps-inbound-<account>-<region>-<id>-<tag>".to_string());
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
                name,
                rules,
                rule_present,
            } => {
                // A rule already holding Temps' rule name is replaced, not
                // added: its warning (from `rule_set_plan`) says how.
                let name_taken = rules.iter().any(|rule| rule.name == names.rule);
                if !rule_present && !name_taken {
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
        self.apply_as(email_domain_id, retention_days, webhook_url, true)
            .await
    }

    /// [`Self::apply`] for a caller that may only create: with
    /// `may_edit_existing` false, a domain that already has a receiving row,
    /// including one left by a failed first attempt or created by a request
    /// that raced this one, is refused (`EditNotPermitted`). The check uses the
    /// same read that decides between creating and updating the row, and the
    /// unique index on `domain_id` makes a concurrent create fail rather than
    /// turn into an update.
    pub async fn apply_as(
        &self,
        email_domain_id: i32,
        retention_days: Option<i32>,
        webhook_url: &str,
        may_edit_existing: bool,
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
        if let (Some(existing), false) = (plan.existing.as_ref(), may_edit_existing) {
            return Err(InboundError::EditNotPermitted {
                inbound_domain_id: existing.id,
                domain: existing.domain.clone(),
            });
        }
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
        // The plan refuses a domain whose provider or region moved, so the
        // provider's region is where this domain's resources live.
        let aws = self
            .aws
            .for_provider(&ctx.provider, &ctx.provider.region)
            .await?;
        let names = ResourceNames::for_domain(email_domain_id, &ctx.domain);

        // Record the attempt first so a failure is visible on the row. An
        // existing row keeps its retention until the bucket's expiration
        // rule has the new value (see `apply_retention`).
        let row = match plan.existing {
            Some(row) => {
                let mut active = row.into_active_model();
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
                    // Nothing is stored for a new domain yet, so its
                    // retention can be recorded before the bucket exists.
                    retention_days: Set(retention_days.unwrap_or(DEFAULT_RETENTION_DAYS)),
                    ..Default::default()
                }
                .insert(self.db.as_ref())
                .await?
            }
        };

        match self
            .run_steps(
                aws.as_ref(),
                row.clone(),
                &ctx,
                &names,
                webhook_url,
                retention_days,
            )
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
        retention_days: Option<i32>,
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
            .unwrap_or_else(|| ResourceNames::bucket(&account, region, row.domain_id, domain));
        aws.ensure_bucket(&bucket)
            .await
            .map_err(|e| InboundError::aws("create the S3 bucket", domain, e))?;
        aws.put_bucket_policy(&bucket, &bucket_policy(&bucket, &account))
            .await
            .map_err(|e| InboundError::aws("allow SES to write to the S3 bucket", domain, e))?;
        let row = self
            .apply_retention(
                row.id,
                RetentionTarget::Bucket(aws, &bucket),
                retention_days,
                domain,
            )
            .await?;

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
        let target =
            match active_set {
                None => {
                    if !self
                        .ensure_temps_rule_set(aws, &account, region, domain)
                        .await?
                    {
                        return Err(InboundError::Precondition {
                            domain: domain.to_string(),
                            reason: not_temps_set_reason(region),
                        });
                    }
                    aws.put_rule(TEMPS_RULE_SET, &spec)
                        .await
                        .map_err(|e| InboundError::aws("create the receipt rule", domain, e))?;
                    // Another set may have been activated since it was read.
                    // Never displace it: SES has no compare-and-set for the
                    // active set, so read again right before activating.
                    match aws.active_rule_set().await.map_err(|e| {
                        InboundError::aws("read the active receipt rule set", domain, e)
                    })? {
                        None => {
                            aws.activate_rule_set(TEMPS_RULE_SET).await.map_err(|e| {
                                InboundError::aws("activate the receipt rule set", domain, e)
                            })?;
                            RuleTarget::TempsSet
                        }
                        // Temps' set, unless it was replaced under the same
                        // name since: then the rule went into the deleted set
                        // and the active one is the user's.
                        Some(set)
                            if set.name == TEMPS_RULE_SET
                                && self.owns_rule_set(&account, region, &set).await? =>
                        {
                            RuleTarget::TempsSet
                        }
                        Some(set) => RuleTarget::UserSet(set),
                    }
                }
                Some(set)
                    if set.name == TEMPS_RULE_SET
                        && self.owns_rule_set(&account, region, &set).await? =>
                {
                    aws.put_rule(TEMPS_RULE_SET, &spec)
                        .await
                        .map_err(|e| InboundError::aws("create the receipt rule", domain, e))?;
                    RuleTarget::TempsSet
                }
                Some(set) => RuleTarget::UserSet(set),
            };
        // Whether mail reaches the rule depends on every rule before it, so
        // the outcome comes from the set as AWS has it now.
        let (set, owned) = match target {
            RuleTarget::TempsSet => {
                let set = aws
                    .describe_rule_set(TEMPS_RULE_SET)
                    .await
                    .map_err(|e| InboundError::aws("read the receipt rule set", domain, e))?
                    .ok_or_else(|| {
                        InboundError::aws(
                            "read the receipt rule set",
                            domain,
                            crate::aws::AwsCallError::new(
                                "ses:DescribeReceiptRuleSet",
                                None,
                                format!("'{TEMPS_RULE_SET}' no longer exists"),
                            ),
                        )
                    })?;
                (set, true)
            }
            RuleTarget::UserSet(set) => (set, false),
        };
        let mut active = row.clone().into_active_model();
        active.rule_set_name = Set(Some(set.name.clone()));
        active.rule_set_owned_by_temps = Set(owned);
        active.last_error = Set(None);
        // Setup read the rules again: what they need replaces the last
        // diagnosis.
        active.rule_problem = Set(None);
        let manual_rule = match rule_outcome(&set, &spec, region) {
            RuleOutcome::Stored { note } => {
                active.status = Set(status::ACTIVE.to_string());
                active.rule_problem = Set(note);
                None
            }
            RuleOutcome::Blocked(reason) => {
                // The rule exists, so the add-a-rule command would be
                // refused; the fix is its position.
                active.status = Set(status::RULE_BLOCKED.to_string());
                active.rule_problem = Set(Some(reason));
                None
            }
            RuleOutcome::Needed { .. } if owned => {
                return Err(InboundError::aws(
                    "create the receipt rule",
                    domain,
                    crate::aws::AwsCallError::new(
                        "ses:DescribeReceiptRuleSet",
                        None,
                        format!(
                            "the rule was written to '{TEMPS_RULE_SET}' but the set has no \
                             enabled rule storing mail for {domain}"
                        ),
                    ),
                ));
            }
            RuleOutcome::Needed { taken: Some(fix) } => {
                active.status = Set(status::AWAITING_RULE.to_string());
                active.rule_problem = Set(Some(fix));
                None
            }
            RuleOutcome::Needed { taken: None } => {
                active.status = Set(status::AWAITING_RULE.to_string());
                Some(manual_rule(&set.name, &spec, region))
            }
        };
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
        // A recorded problem means a create command would be refused (the
        // rule name is taken); the problem says what to run instead.
        if domain.status != status::AWAITING_RULE
            || domain.rule_set_owned_by_temps
            || domain.rule_problem.is_some()
        {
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

    /// The receiving domain set up for sending domain `email_domain_id`, if any.
    pub async fn find_for_email_domain(
        &self,
        email_domain_id: i32,
    ) -> Result<Option<email_inbound_domains::Model>, InboundError> {
        Ok(email_inbound_domains::Entity::find()
            .filter(email_inbound_domains::Column::DomainId.eq(email_domain_id))
            .one(self.db.as_ref())
            .await?)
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
    /// owns; everything else in AWS (bucket with the raw messages, topic, a
    /// rule in the user's own set) is left and listed for the user to
    /// remove. The domain's addresses and received mail are deleted with it.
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
                let aws = self.aws.for_provider(&provider, &row.region).await?;
                // The flag describes the set setup saw; the set may have
                // been replaced under the same name since. Only the set
                // Temps created and recorded is changed.
                match self
                    .still_temps_set(aws.as_ref(), &row.region, &rule_set, &row.domain)
                    .await
                {
                    Ok(true) => {
                        if let Err(error) = aws.delete_rule(&rule_set, &row.rule_name).await {
                            warn!(
                                inbound_domain_id = id,
                                %error,
                                "Could not remove Temps' receipt rule"
                            );
                            left_in_aws.push(format!(
                                "Receipt rule '{}' in rule set '{rule_set}' (removing it failed: \
                                 {error})",
                                row.rule_name
                            ));
                        }
                    }
                    Ok(false) => left_in_aws.push(format!(
                        "Receipt rule '{}' in rule set '{rule_set}': the set is no longer the one \
                         Temps created, so Temps did not change it; remove the rule yourself if \
                         it is there",
                        row.rule_name
                    )),
                    Err(error) => {
                        warn!(
                            inbound_domain_id = id,
                            %error,
                            "Could not confirm Temps' receipt rule set before removing its rule"
                        );
                        left_in_aws.push(format!(
                            "Receipt rule '{}' in rule set '{rule_set}': Temps could not confirm \
                             the set is the one it created ({error}), so it did not change it",
                            row.rule_name
                        ));
                    }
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
        let provider = self
            .provider_service
            .get(row.provider_id)
            .await
            .map_err(|_| InboundError::ProviderNotFound {
                provider_id: row.provider_id,
            })?;
        let aws = self.aws.for_provider(&provider, &row.region).await?;
        // The bucket is read from the locked row: setup may create it
        // between this read and the lock.
        self.apply_retention(
            id,
            RetentionTarget::RowBucket(aws.as_ref()),
            Some(retention_days),
            &row.domain,
        )
        .await
    }

    /// Change a domain's retention in S3 and in the database together.
    ///
    /// Mailbox cleanup deletes rows older than the database value, so the
    /// database never gets a value S3 does not have yet: the bucket's
    /// expiration rule changes first. The domain row stays locked from
    /// reading the old value to committing the new one, so concurrent
    /// changes (Apply and a retention update) apply one after the other and
    /// S3 ends with the value the database records. The lock is held across
    /// the S3 call, which the client bounds with a per-call timeout
    /// (`aws::CALL_TIMEOUT`); this is a rare, operator-driven write.
    ///
    /// When the change fails after S3 was asked for a value the database
    /// does not keep, the database value is put back right away (best
    /// effort), and the domain is marked for [`Self::reconcile_retention`]:
    /// a request that timed out on this side can still reach S3 after the
    /// put-back, and only writing the database value again later undoes it.
    async fn apply_retention(
        &self,
        id: i32,
        target: RetentionTarget<'_>,
        retention_days: Option<i32>,
        domain: &str,
    ) -> Result<email_inbound_domains::Model, InboundError> {
        let txn = self.db.begin().await?;
        let row = email_inbound_domains::Entity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await?
            .ok_or(InboundError::DomainNotFound { id })?;
        let kept = row.retention_days;
        // No value asked for keeps the retention the row has now, read
        // under the lock: a change committed since setup planned stays.
        let retention_days = retention_days.unwrap_or(kept);
        let (aws, bucket) = match target {
            RetentionTarget::Bucket(aws, bucket) => (aws, Some(bucket.to_string())),
            RetentionTarget::RowBucket(aws) => (aws, row.bucket.clone()),
        };
        if let Some(bucket) = &bucket {
            if let Err(error) = aws.put_bucket_expiration(bucket, retention_days).await {
                drop(txn);
                if kept != retention_days {
                    self.restore_expiration(id, aws, bucket).await;
                }
                return Err(InboundError::aws(
                    "set the S3 bucket expiration",
                    domain,
                    error,
                ));
            }
        }
        let mut active = row.into_active_model();
        active.retention_days = Set(retention_days);
        if bucket.is_some() {
            active.bucket = Set(bucket.clone());
        }
        let written = match active.update(&txn).await {
            Ok(updated) => txn.commit().await.map(|()| updated),
            Err(error) => {
                // End it now: the put-back below needs a pooled
                // connection, and with a pool of one this transaction
                // holds it until it is dropped.
                drop(txn);
                Err(error)
            }
        };
        match written {
            Ok(updated) => Ok(updated),
            Err(error) => {
                if let Some(bucket) = &bucket {
                    if kept != retention_days {
                        self.restore_expiration(id, aws, bucket).await;
                    }
                }
                Err(error.into())
            }
        }
    }

    /// After a retention change failed part-way: put the bucket's
    /// expiration back to the retention the database has now, and mark the
    /// domain for [`Self::reconcile_retention`]. Runs under the row lock and
    /// reads the committed value, so a change that succeeded meanwhile is
    /// never overwritten with an older one; records the bucket if the row
    /// has none yet, so the reconcile pass knows what to write. Best effort:
    /// logged when it fails.
    async fn restore_expiration(&self, id: i32, aws: &dyn InboundAws, bucket: &str) {
        if let Err(error) = self.try_restore_expiration(id, aws, bucket).await {
            warn!(
                inbound_domain_id = id,
                bucket,
                %error,
                "Could not put back the bucket's expiration after the retention change failed; \
                 S3 and Temps may disagree until the next change"
            );
        }
    }

    async fn try_restore_expiration(
        &self,
        id: i32,
        aws: &dyn InboundAws,
        bucket: &str,
    ) -> Result<(), InboundError> {
        let txn = self.db.begin().await?;
        let Some(row) = email_inbound_domains::Entity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Ok(());
        };
        if let Err(error) = aws.put_bucket_expiration(bucket, row.retention_days).await {
            // Still marked below: the reconcile pass tries again.
            warn!(
                inbound_domain_id = id,
                bucket,
                %error,
                "Could not put back the bucket's expiration right away"
            );
        }
        let has_bucket = row.bucket.is_some();
        let mut active = row.into_active_model();
        if !has_bucket {
            active.bucket = Set(Some(bucket.to_string()));
        }
        active.retention_reconcile_at = Set(Some(
            chrono::Utc::now() + chrono::Duration::seconds(RECONCILE_DELAY_SECS),
        ));
        active.update(&txn).await?;
        txn.commit().await?;
        Ok(())
    }

    /// Mark a domain's bucket expiration to be written again from the
    /// database once any request still in flight has landed. Best effort:
    /// logged when it fails.
    async fn schedule_reconcile(&self, id: i32) {
        use sea_orm::sea_query::Expr;
        let at = chrono::Utc::now() + chrono::Duration::seconds(RECONCILE_DELAY_SECS);
        if let Err(error) = email_inbound_domains::Entity::update_many()
            .col_expr(
                email_inbound_domains::Column::RetentionReconcileAt,
                Expr::value(Some(at)),
            )
            .filter(email_inbound_domains::Column::Id.eq(id))
            .exec(self.db.as_ref())
            .await
        {
            warn!(
                inbound_domain_id = id,
                %error,
                "Could not schedule writing the bucket's expiration again; S3 and Temps may \
                 disagree until the next retention change"
            );
        }
    }

    /// Write the database's retention to the bucket of every domain marked
    /// by a failed change whose delay has passed, and clear the mark. A
    /// domain whose write fails stays marked and is tried again later.
    /// Returns how many buckets were written.
    pub async fn reconcile_retention(&self) -> Result<usize, InboundError> {
        use sea_orm::{QueryOrder, QuerySelect};
        let now = chrono::Utc::now();
        let due: Vec<i32> = email_inbound_domains::Entity::find()
            .select_only()
            .column(email_inbound_domains::Column::Id)
            .filter(email_inbound_domains::Column::RetentionReconcileAt.lte(now))
            .order_by_asc(email_inbound_domains::Column::RetentionReconcileAt)
            .limit(RECONCILE_BATCH)
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        let mut written = 0;
        for id in due {
            match self.reconcile_one(id).await {
                Ok(true) => written += 1,
                Ok(false) => {}
                Err(error) => {
                    warn!(
                        inbound_domain_id = id,
                        %error,
                        "Could not write the bucket's expiration again; retrying later"
                    );
                    self.schedule_reconcile(id).await;
                }
            }
        }
        Ok(written)
    }

    async fn reconcile_one(&self, id: i32) -> Result<bool, InboundError> {
        let txn = self.db.begin().await?;
        let Some(row) = email_inbound_domains::Entity::find_by_id(id)
            .lock_exclusive()
            .one(&txn)
            .await?
        else {
            return Ok(false);
        };
        if row
            .retention_reconcile_at
            .is_none_or(|at| at > chrono::Utc::now())
        {
            return Ok(false);
        }
        let wrote = if let Some(bucket) = &row.bucket {
            // Read on the open transaction: a second connection could wait
            // forever on a pool this transaction already exhausts.
            let provider = email_providers::Entity::find_by_id(row.provider_id)
                .one(&txn)
                .await?
                .ok_or(InboundError::ProviderNotFound {
                    provider_id: row.provider_id,
                })?;
            let aws = self.aws.for_provider(&provider, &row.region).await?;
            aws.put_bucket_expiration(bucket, row.retention_days)
                .await
                .map_err(|e| InboundError::aws("set the S3 bucket expiration", &row.domain, e))?;
            info!(
                inbound_domain_id = id,
                bucket,
                retention_days = row.retention_days,
                "Wrote the bucket's expiration again after a failed retention change"
            );
            true
        } else {
            false
        };
        let mut active = row.into_active_model();
        active.retention_reconcile_at = Set(None);
        active.update(&txn).await?;
        txn.commit().await?;
        Ok(wrote)
    }

    async fn rule_set_record(
        &self,
        account: &str,
        region: &str,
        name: &str,
    ) -> Result<Option<email_inbound_rule_sets::Model>, InboundError> {
        Ok(email_inbound_rule_sets::Entity::find()
            .filter(email_inbound_rule_sets::Column::AccountId.eq(account))
            .filter(email_inbound_rule_sets::Column::Region.eq(region))
            .filter(email_inbound_rule_sets::Column::Name.eq(name))
            .one(self.db.as_ref())
            .await?)
    }

    /// Whether `set` is the set Temps created under its name. A set whose
    /// creation Temps did not get to record is recorded now, when it
    /// matches that attempt.
    async fn owns_rule_set(
        &self,
        account: &str,
        region: &str,
        set: &ActiveRuleSet,
    ) -> Result<bool, InboundError> {
        let record = self.rule_set_record(account, region, &set.name).await?;
        match set_ownership(record.as_ref(), set) {
            SetOwnership::Recorded => Ok(true),
            SetOwnership::Interrupted => {
                let Some(claim) = record.and_then(|record| record.claim_token) else {
                    return Ok(false);
                };
                self.confirm_rule_set(account, region, set, claim).await?;
                info!(
                    account,
                    region,
                    rule_set = %set.name,
                    "Recorded the receipt rule set an interrupted setup created"
                );
                Ok(true)
            }
            SetOwnership::NotTemps => Ok(false),
        }
    }

    /// Whether the set named `name` is, right now, the one Temps created
    /// and recorded. Read-only: an unrecorded set is never adopted here.
    async fn still_temps_set(
        &self,
        aws: &dyn InboundAws,
        region: &str,
        name: &str,
        domain: &str,
    ) -> Result<bool, InboundError> {
        let account = aws
            .account_id()
            .await
            .map_err(|e| InboundError::aws("read the AWS account", domain, e))?;
        let Some(set) = aws
            .describe_rule_set(name)
            .await
            .map_err(|e| InboundError::aws("read the receipt rule set", domain, e))?
        else {
            return Ok(false);
        };
        let record = self.rule_set_record(&account, region, name).await?;
        Ok(set_ownership(record.as_ref(), &set) == SetOwnership::Recorded)
    }

    /// Make sure Temps' rule set exists and is the one Temps created:
    /// create it when it does not exist. `false` when a set with that name
    /// exists and is not Temps'.
    async fn ensure_temps_rule_set(
        &self,
        aws: &dyn InboundAws,
        account: &str,
        region: &str,
        domain: &str,
    ) -> Result<bool, InboundError> {
        let describe = |error| InboundError::aws("read the receipt rule set", domain, error);
        if let Some(set) = aws
            .describe_rule_set(TEMPS_RULE_SET)
            .await
            .map_err(describe)?
        {
            return self.owns_rule_set(account, region, &set).await;
        }
        // Record the attempt before creating, so a set created by a call
        // whose outcome is lost (a crash, a failed write right after) is
        // recognised by the next run instead of looking like someone else's.
        let claim = self
            .claim_rule_set(account, region, TEMPS_RULE_SET, domain)
            .await?;
        let created = match aws.create_rule_set(TEMPS_RULE_SET).await {
            Ok(created) => created,
            Err(error) => {
                // AWS answered, so it created nothing: the claim must not
                // vouch for a set someone creates later. Without an answer
                // (a timeout) the set may exist, and the claim stays.
                if error.code.is_some() {
                    self.drop_claim(claim).await?;
                }
                return Err(InboundError::aws(
                    "create the receipt rule set",
                    domain,
                    error,
                ));
            }
        };
        if !created {
            // A set with this name appeared since the lookup (the call is
            // never retried, so not by this run). It may be the one another
            // setup created and recorded meanwhile: it is Temps' only when
            // it matches that record. Never adopted from a claim here: a
            // live claim is another run's to confirm.
            self.drop_claim(claim).await?;
            let Some(set) = aws
                .describe_rule_set(TEMPS_RULE_SET)
                .await
                .map_err(describe)?
            else {
                return Ok(false);
            };
            let record = self.rule_set_record(account, region, &set.name).await?;
            return Ok(set_ownership(record.as_ref(), &set) == SetOwnership::Recorded);
        }
        let set = aws
            .describe_rule_set(TEMPS_RULE_SET)
            .await
            .map_err(describe)?
            .ok_or_else(|| {
                InboundError::aws(
                    "read the receipt rule set",
                    domain,
                    crate::aws::AwsCallError::new(
                        "ses:DescribeReceiptRuleSet",
                        None,
                        format!("'{TEMPS_RULE_SET}' was created but AWS does not return it"),
                    ),
                )
            })?;
        if set.created_at.is_none() {
            // Nothing would tell this set from one created later under the
            // same name, so it is not recorded as Temps' or used.
            return Err(InboundError::Precondition {
                domain: domain.to_string(),
                reason: format!(
                    "AWS created the receipt rule set '{TEMPS_RULE_SET}' in {region} but did not \
                     report when, so Temps cannot tell it apart from a set created later under \
                     the same name. Temps left it unchanged and inactive; delete it or activate \
                     your own rule set and run setup again"
                ),
            });
        }
        self.confirm_rule_set(account, region, &set, claim).await?;
        Ok(true)
    }

    /// Forget this run's claim, whose creation attempt is known to have
    /// created nothing. A confirmed identity on the same record stays; a
    /// record with none is removed.
    async fn drop_claim(&self, claim: uuid::Uuid) -> Result<(), InboundError> {
        use sea_orm::sea_query::Expr;
        email_inbound_rule_sets::Entity::delete_many()
            .filter(email_inbound_rule_sets::Column::ClaimToken.eq(claim))
            .filter(email_inbound_rule_sets::Column::ConfirmedAt.is_null())
            .exec(self.db.as_ref())
            .await?;
        email_inbound_rule_sets::Entity::update_many()
            .col_expr(
                email_inbound_rule_sets::Column::ClaimToken,
                Expr::value(Option::<uuid::Uuid>::None),
            )
            .col_expr(
                email_inbound_rule_sets::Column::ClaimedAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .filter(email_inbound_rule_sets::Column::ClaimToken.eq(claim))
            .exec(self.db.as_ref())
            .await?;
        Ok(())
    }

    /// Record that this run is about to create `name`, and return the
    /// claim's token. Only one run holds a live claim: a claim younger than
    /// [`CLAIM_WINDOW_SECS`] belongs to a setup running right now and this
    /// one is refused; an older one ended without a set and is replaced.
    /// The confirmed identity is left as it is: the lookup that found no set
    /// may already be stale, and only a confirmed creation on this claim
    /// replaces it.
    async fn claim_rule_set(
        &self,
        account: &str,
        region: &str,
        name: &str,
        domain: &str,
    ) -> Result<uuid::Uuid, InboundError> {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        let token = uuid::Uuid::new_v4();
        let result = self
            .db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Postgres,
                "INSERT INTO email_inbound_rule_sets (account_id, region, name, claim_token, \
                 claimed_at) VALUES ($1, $2, $3, $4, now()) \
                 ON CONFLICT (account_id, region, name) DO UPDATE SET \
                 claim_token = EXCLUDED.claim_token, claimed_at = now() \
                 WHERE email_inbound_rule_sets.claim_token IS NULL \
                 OR email_inbound_rule_sets.claimed_at IS NULL \
                 OR email_inbound_rule_sets.claimed_at < now() - make_interval(secs => $5)",
                [
                    account.into(),
                    region.into(),
                    name.into(),
                    token.into(),
                    (CLAIM_WINDOW_SECS as f64).into(),
                ],
            ))
            .await?;
        if result.rows_affected() == 0 {
            return Err(InboundError::Precondition {
                domain: domain.to_string(),
                reason: format!(
                    "Another setup in this AWS account is creating the receipt rule set \
                     '{name}' in {region} right now; run setup again in a minute"
                ),
            });
        }
        Ok(token)
    }

    /// Record `set` as the one Temps created, by the identity AWS gave it,
    /// on the claim `claim`. Fails when that claim no longer exists.
    async fn confirm_rule_set(
        &self,
        account: &str,
        region: &str,
        set: &ActiveRuleSet,
        claim: uuid::Uuid,
    ) -> Result<(), InboundError> {
        use sea_orm::sea_query::Expr;
        let result = email_inbound_rule_sets::Entity::update_many()
            .col_expr(
                email_inbound_rule_sets::Column::AwsCreatedAt,
                Expr::value(set.created_at),
            )
            .col_expr(
                email_inbound_rule_sets::Column::ConfirmedAt,
                Expr::value(Some(chrono::Utc::now())),
            )
            .col_expr(
                email_inbound_rule_sets::Column::ClaimToken,
                Expr::value(Option::<uuid::Uuid>::None),
            )
            .col_expr(
                email_inbound_rule_sets::Column::ClaimedAt,
                Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .filter(email_inbound_rule_sets::Column::AccountId.eq(account))
            .filter(email_inbound_rule_sets::Column::Region.eq(region))
            .filter(email_inbound_rule_sets::Column::Name.eq(&set.name))
            .filter(email_inbound_rule_sets::Column::ClaimToken.eq(claim))
            .exec(self.db.as_ref())
            .await?;
        if result.rows_affected == 0 {
            // Another run that found this set first may have recorded it
            // on this run's claim: then it is recorded as this very set.
            let record = self.rule_set_record(account, region, &set.name).await?;
            if set_ownership(record.as_ref(), set) == SetOwnership::Recorded {
                return Ok(());
            }
            return Err(InboundError::Precondition {
                domain: set.name.clone(),
                reason: format!(
                    "The record of the receipt rule set '{}' in {region} changed while setup was \
                     creating it, so Temps does not treat it as its own; run setup again",
                    set.name
                ),
            });
        }
        Ok(())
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

/// Which bucket a retention change writes to.
enum RetentionTarget<'a> {
    /// Setup provisions this bucket.
    Bucket(&'a dyn InboundAws, &'a str),
    /// A retention update: the bucket the locked row has, if any.
    RowBucket(&'a dyn InboundAws),
}

/// How far S3's clock and a SigV4 request's signing time may differ before
/// S3 refuses the request (`RequestTimeTooSkewed`).
const SIGV4_MAX_SKEW_SECS: i64 = 15 * 60;
/// How long after a failed retention change the bucket's expiration is
/// written again: past the latest moment a request already sent can still
/// take effect. Its last attempt is signed within `aws::CALL_TIMEOUT`, and
/// S3 accepts that signature until 15 minutes after its signing time on
/// S3's clock. That signing time is at most 15 minutes ahead of S3 (from a
/// host clock further ahead every request is refused), so nothing sent now
/// lands more than `CALL_TIMEOUT` plus 30 minutes later. Five minutes more
/// cover S3 applying an accepted write.
const RECONCILE_DELAY_SECS: i64 =
    crate::aws::CALL_TIMEOUT.as_secs() as i64 + 2 * SIGV4_MAX_SKEW_SECS + 5 * 60;
/// Domains reconciled per pass.
const RECONCILE_BATCH: u64 = 20;

/// How far from the moment Temps started creating its rule set a set
/// with that name may have been created and still be that attempt's:
/// covers the clock difference between this host and AWS.
const CLAIM_SKEW_SECS: i64 = 120;
/// Creating the set follows the claim within seconds; a set created later
/// than this after it was made by someone else.
const CLAIM_WINDOW_SECS: i64 = 600;

/// Whose a rule set with Temps' reserved name is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetOwnership {
    /// The set Temps created and recorded (same name and creation time).
    Recorded,
    /// Temps started creating a set under this name and did not get to
    /// record it; this set was created right then and holds only rules
    /// Temps writes.
    Interrupted,
    /// Someone else's, or one that replaced the set Temps created.
    NotTemps,
}

fn set_ownership(
    record: Option<&email_inbound_rule_sets::Model>,
    set: &ActiveRuleSet,
) -> SetOwnership {
    let Some(record) = record else {
        return SetOwnership::NotTemps;
    };
    // Both creation times must be known: two sets that report none cannot
    // be told apart.
    let Some(created) = set.created_at else {
        return SetOwnership::NotTemps;
    };
    if record.confirmed_at.is_some() && record.aws_created_at == Some(created) {
        return SetOwnership::Recorded;
    }
    // Otherwise only a claim whose creation was never recorded can vouch
    // for the set.
    let (Some(_), Some(claimed)) = (record.claim_token, record.claimed_at) else {
        return SetOwnership::NotTemps;
    };
    let in_window = created >= claimed - chrono::Duration::seconds(CLAIM_SKEW_SECS)
        && created <= claimed + chrono::Duration::seconds(CLAIM_WINDOW_SECS);
    let only_temps_rules = set
        .rules
        .iter()
        .all(|rule| rule.name.starts_with(RULE_NAME_PREFIX));
    if in_window && only_temps_rules {
        SetOwnership::Interrupted
    } else {
        SetOwnership::NotTemps
    }
}

fn not_temps_set_reason(region: &str) -> String {
    format!(
        "A receipt rule set named '{TEMPS_RULE_SET}' already exists in {region}, and Temps did \
         not create it, so Temps will not change or activate it. Rename or delete that set, or \
         activate your own rule set and run setup again to get the rule to add to it"
    )
}

/// Where a domain's mail goes in a rule set, evaluated in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RuleReach {
    /// This rule stores the mail in Temps' bucket and notifies the topic.
    /// `stopped` lists addresses an earlier rule stops before it: those
    /// inboxes receive nothing, the rest of the domain does.
    Stored {
        rule: String,
        stopped: Vec<StoppedAddress>,
    },
    /// This enabled rule covers the whole domain and stops evaluation
    /// before any rule that would store it.
    StoppedBy { rule: String },
    /// No rule stores it.
    Missing,
}

/// One address of the domain whose mail an earlier rule stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoppedAddress {
    pub address: String,
    pub rule: String,
}

/// Follow `domain`'s mail through `rules` the way SES does: rules in
/// order, and a Stop action ends the whole rule set for the recipients the
/// rule matched.
pub(crate) fn rule_reach(
    rules: &[ReceiptRuleSummary],
    domain: &str,
    bucket: &str,
    topic_arn: &str,
) -> RuleReach {
    let mut stopped = Vec::new();
    // Addresses an earlier rule already stored in Temps' bucket: a Stop
    // after that does not undo the delivery.
    let mut stored: Vec<String> = Vec::new();
    for rule in rules {
        if rule_matches(rule, domain, bucket, topic_arn) {
            return RuleReach::Stored {
                rule: rule.name.clone(),
                stopped,
            };
        }
        if !rule.enabled {
            continue;
        }
        if stores_before_stop(rule, bucket, topic_arn) {
            stored.extend(addresses_in_domain(rule, domain));
            continue;
        }
        if !rule.action_kinds.iter().any(|kind| kind == "Stop") {
            continue;
        }
        if covers_domain(rule, domain) {
            return RuleReach::StoppedBy {
                rule: rule.name.clone(),
            };
        }
        for address in addresses_in_domain(rule, domain) {
            if !stored.contains(&address)
                && !stopped
                    .iter()
                    .any(|s: &StoppedAddress| s.address == address)
            {
                stopped.push(StoppedAddress {
                    address,
                    rule: rule.name.clone(),
                });
            }
        }
    }
    RuleReach::Missing
}

/// The single addresses of `domain` a rule lists as recipients.
fn addresses_in_domain(rule: &ReceiptRuleSummary, domain: &str) -> Vec<String> {
    rule.recipients
        .iter()
        .filter_map(|recipient| {
            let (_, host) = recipient.rsplit_once('@')?;
            host.eq_ignore_ascii_case(domain)
                .then(|| recipient.to_ascii_lowercase())
        })
        .collect()
}

/// Whether a rule applies to every address of `domain`: no recipients (all
/// mail), the domain itself, or a `.parent` entry covering it.
fn covers_domain(rule: &ReceiptRuleSummary, domain: &str) -> bool {
    let domain = domain.to_ascii_lowercase();
    rule.recipients.is_empty()
        || rule.recipients.iter().any(|recipient| {
            let recipient = recipient.to_ascii_lowercase();
            recipient == domain
                || (recipient.starts_with('.') && domain.ends_with(recipient.as_str()))
        })
}

/// What a rule set does with a domain's mail, for the domain's status.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RuleOutcome {
    /// A rule stores it in Temps' bucket and notifies the topic. `note`
    /// names addresses an earlier rule stops, when there are any.
    Stored { note: Option<String> },
    /// A rule that would store it exists, but an earlier rule stops
    /// evaluation first; the reason says which, and how to fix it.
    Blocked(String),
    /// No rule stores it: the user adds Temps' rule. SES puts a rule
    /// created without a position first, so it runs before any Stop.
    /// `taken` explains how to fix a rule that already has Temps' rule
    /// name (SES refuses a second rule with that name).
    Needed { taken: Option<String> },
}

fn rule_outcome(set: &ActiveRuleSet, spec: &RuleSpec, region: &str) -> RuleOutcome {
    let (domain, bucket, topic_arn) = (
        spec.domain.as_str(),
        spec.bucket.as_str(),
        spec.topic_arn.as_str(),
    );
    match rule_reach(&set.rules, domain, bucket, topic_arn) {
        RuleReach::Stored { stopped, .. } => RuleOutcome::Stored {
            note: stopped_note(&stopped, &set.name),
        },
        RuleReach::StoppedBy { rule: blocker } => match set
            .rules
            .iter()
            .find(|rule| rule_matches(rule, domain, bucket, topic_arn))
        {
            Some(storing) => RuleOutcome::Blocked(format!(
                "Rule '{blocker}' in rule set '{set_name}' stops rule evaluation for {domain} \
                 before rule '{storing}' stores the mail, so no mail reaches Temps. Move \
                 '{storing}' first (aws ses set-receipt-rule-position --region {region} \
                 --rule-set-name {set_name} --rule-name {storing}) or remove the Stop action \
                 from '{blocker}', then run setup again",
                set_name = set.name,
                storing = storing.name,
            )),
            None => needed(set, spec, region),
        },
        RuleReach::Missing => needed(set, spec, region),
    }
}

fn needed(set: &ActiveRuleSet, spec: &RuleSpec, region: &str) -> RuleOutcome {
    let taken = set
        .rules
        .iter()
        .any(|rule| rule.name == spec.name)
        .then(|| {
            format!(
            "Rule '{name}' in rule set '{set_name}' has Temps' rule name but does not store mail \
             for {domain} in {bucket} (it is disabled, covers other recipients, stores \
             elsewhere or stops first). Replace it with Temps' rule: aws ses \
             update-receipt-rule --region {region} --rule-set-name {set_name} --rule '{json}', \
             then run setup again",
            name = spec.name,
            set_name = set.name,
            domain = spec.domain,
            bucket = spec.bucket,
            json = rule_json(spec),
        )
        });
    RuleOutcome::Needed { taken }
}

/// Which addresses an earlier rule keeps from Temps, for the domain.
fn stopped_note(stopped: &[StoppedAddress], set_name: &str) -> Option<String> {
    if stopped.is_empty() {
        return None;
    }
    let list = stopped
        .iter()
        .map(|s| format!("{} (rule '{}')", s.address, s.rule))
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Mail to {list} stops at that rule in rule set '{set_name}' before Temps' rule, so \
         those inboxes receive nothing; the rest of the domain receives. Move Temps' rule \
         above it or remove its Stop action if those addresses should reach Temps"
    ))
}

/// Where Temps' rule ends up.
enum RuleTarget {
    /// Temps' own set (created or recorded by Temps).
    TempsSet,
    /// The user's active set: the user adds the rule.
    UserSet(ActiveRuleSet),
}

/// Why a receiving domain cannot be set up again with `provider`: its
/// bucket, topic and rule live with the provider and region it was set up
/// with, and moving them is not something setup does silently.
fn moved_reason(
    row: &email_inbound_domains::Model,
    provider: &email_providers::Model,
) -> Option<String> {
    if row.provider_id == provider.id && row.region == provider.region {
        return None;
    }
    Some(format!(
        "'{}' receives through provider {} in {}, but its email domain now uses provider {} in \
         {}. Its bucket, topic and receipt rule stay where they were set up: stop receiving on \
         it, then set it up again to receive through the new provider or region",
        row.domain, row.provider_id, row.region, provider.id, provider.region
    ))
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

/// The plan's rule-set step, and a warning when the user's set needs a
/// change other than adding the rule (the same classification Apply uses).
fn rule_set_plan(
    active: Option<ActiveRuleSet>,
    owns_temps_set: bool,
    domain: &str,
    existing: Option<&email_inbound_domains::Model>,
    rule_name: &str,
    region: &str,
) -> (RuleSetPlan, Option<String>) {
    match active {
        None => (
            RuleSetPlan::CreateAndActivate {
                name: TEMPS_RULE_SET.to_string(),
            },
            None,
        ),
        Some(set) if set.name == TEMPS_RULE_SET && owns_temps_set => {
            (RuleSetPlan::AddToTempsSet { name: set.name }, None)
        }
        Some(set) => {
            let (rule_present, warning) =
                match existing.and_then(|row| row.bucket.clone().zip(row.topic_arn.clone())) {
                    Some((bucket, topic_arn)) => {
                        let spec = RuleSpec {
                            name: rule_name.to_string(),
                            domain: domain.to_string(),
                            bucket,
                            object_key_prefix: OBJECT_PREFIX.to_string(),
                            topic_arn,
                        };
                        match rule_outcome(&set, &spec, region) {
                            RuleOutcome::Stored { note } => (true, note),
                            // The rule exists; what it needs is in the warning.
                            RuleOutcome::Blocked(reason) => (true, Some(reason)),
                            RuleOutcome::Needed { taken } => (false, taken),
                        }
                    }
                    None => (set.rules.iter().any(|rule| rule.name == rule_name), None),
                };
            (
                RuleSetPlan::UserOwned {
                    name: set.name,
                    rules: set.rules,
                    rule_present,
                },
                warning,
            )
        }
    }
}

/// Whether `rule` delivers `domain`'s mail to Temps' bucket and topic: it
/// is enabled, covers every address of the domain (as SES matches
/// recipients), and its S3 action runs before any Stop
/// action (SES evaluates actions in order and a Stop ends evaluation).
pub(crate) fn rule_matches(
    rule: &ReceiptRuleSummary,
    domain: &str,
    bucket: &str,
    topic_arn: &str,
) -> bool {
    rule.enabled && covers_domain(rule, domain) && stores_before_stop(rule, bucket, topic_arn)
}

/// Whether the rule's S3 action into Temps' bucket and topic runs before
/// any Stop action in it.
fn stores_before_stop(rule: &ReceiptRuleSummary, bucket: &str, topic_arn: &str) -> bool {
    let mut s3_actions = rule.s3_actions.iter();
    for kind in &rule.action_kinds {
        match kind.as_str() {
            "Stop" => return false,
            "S3" if s3_actions.next().is_some_and(|a| {
                a.bucket == bucket && a.topic_arn.as_deref() == Some(topic_arn)
            }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn manual_rule(rule_set: &str, spec: &RuleSpec, region: &str) -> ManualRule {
    let rule_json = rule_json(spec);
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

/// Temps' rule as the JSON the AWS CLI takes.
fn rule_json(spec: &RuleSpec) -> String {
    serde_json::json!({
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
    })
    .to_string()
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
/// addition to sending. S3 and SNS access is limited to the buckets and
/// topics Temps names (`temps-inbound-*`, `temps-email-inbound-*`). SES
/// receipt-rule actions and `ses:GetAccount` take no resource-level
/// permissions, so only they use `"Resource": "*"`.
pub const IAM_POLICY: &str = r#"{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Sid": "TempsReceivingRules",
      "Effect": "Allow",
      "Action": [
        "ses:DescribeActiveReceiptRuleSet",
        "ses:CreateReceiptRuleSet",
        "ses:SetActiveReceiptRuleSet",
        "ses:DescribeReceiptRuleSet",
        "ses:DescribeReceiptRule",
        "ses:CreateReceiptRule",
        "ses:UpdateReceiptRule",
        "ses:DeleteReceiptRule",
        "ses:GetAccount"
      ],
      "Resource": "*"
    },
    {
      "Sid": "TempsReceivingBuckets",
      "Effect": "Allow",
      "Action": [
        "s3:CreateBucket",
        "s3:PutBucketPolicy",
        "s3:GetBucketPolicy",
        "s3:PutLifecycleConfiguration",
        "s3:ListBucket"
      ],
      "Resource": "arn:aws:s3:::temps-inbound-*"
    },
    {
      "Sid": "TempsReceivingMessages",
      "Effect": "Allow",
      "Action": [
        "s3:GetObject",
        "s3:DeleteObject"
      ],
      "Resource": "arn:aws:s3:::temps-inbound-*/*"
    },
    {
      "Sid": "TempsReceivingTopics",
      "Effect": "Allow",
      "Action": [
        "sns:CreateTopic",
        "sns:SetTopicAttributes",
        "sns:Subscribe",
        "sns:ListSubscriptionsByTopic"
      ],
      "Resource": "arn:aws:sns:*:*:temps-email-inbound-*"
    }
  ]
}"#;

#[cfg(test)]
mod tests;
