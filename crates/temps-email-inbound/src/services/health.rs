// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! "Does it work?" for one receiving domain.
//!
//! Every check returns pass, warn, fail or unknown with the reason and the
//! exact fix. AWS calls happen only when someone opens the health view; the
//! result is cached for 60 s and never polled in the background.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sea_orm::{DatabaseConnection, EntityTrait};
use temps_email::{EmailProviderType, ProviderService};
use temps_entities::{email_domains, email_inbound_domains};
use tokio::sync::Mutex;

use super::setup::{rule_reach, RuleReach, SetupService};
use super::{ses_inbound_mx_host, status, unreachable_reason, AwsFactory, MxResolver};
use crate::aws::{InboundAws, SubscriptionState};
use crate::error::InboundError;

const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckStatus {
    Pass,
    Unknown,
    Warn,
    Fail,
}

#[derive(Debug, Clone)]
pub struct HealthCheck {
    pub key: &'static str,
    pub title: &'static str,
    pub status: CheckStatus,
    pub reason: String,
    /// What to do about it, when it is not passing.
    pub fix: Option<String>,
}

impl HealthCheck {
    fn new(key: &'static str, title: &'static str, status: CheckStatus, reason: String) -> Self {
        Self {
            key,
            title,
            status,
            reason,
            fix: None,
        }
    }

    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

#[derive(Debug, Clone)]
pub struct HealthSection {
    pub key: &'static str,
    pub title: &'static str,
    pub checks: Vec<HealthCheck>,
}

#[derive(Debug, Clone)]
pub struct HealthReport {
    pub inbound_domain_id: i32,
    pub domain: String,
    /// The worst status of any check (unknown counts only if nothing else
    /// is known).
    pub overall: CheckStatus,
    pub sections: Vec<HealthSection>,
    pub checked_at: temps_core::DBDateTime,
}

pub struct HealthService {
    db: Arc<DatabaseConnection>,
    provider_service: Arc<ProviderService>,
    aws: Arc<dyn AwsFactory>,
    mx: Arc<dyn MxResolver>,
    cache: Mutex<HashMap<i32, (Instant, HealthReport)>>,
}

impl HealthService {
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
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn check(
        &self,
        inbound_domain_id: i32,
        webhook_url: &str,
        refresh: bool,
    ) -> Result<HealthReport, InboundError> {
        if !refresh {
            if let Some((at, report)) = self.cache.lock().await.get(&inbound_domain_id) {
                if at.elapsed() < CACHE_TTL {
                    return Ok(report.clone());
                }
            }
        }
        let report = self.run(inbound_domain_id, webhook_url).await?;
        let mut cache = self.cache.lock().await;
        cache.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
        cache.insert(inbound_domain_id, (Instant::now(), report.clone()));
        Ok(report)
    }

    async fn run(
        &self,
        inbound_domain_id: i32,
        webhook_url: &str,
    ) -> Result<HealthReport, InboundError> {
        let domain = email_inbound_domains::Entity::find_by_id(inbound_domain_id)
            .one(self.db.as_ref())
            .await?
            .ok_or(InboundError::DomainNotFound {
                id: inbound_domain_id,
            })?;
        let provider =
            crate::services::load_provider(&self.provider_service, domain.provider_id).await?;
        let email_domain = email_domains::Entity::find_by_id(domain.domain_id)
            .one(self.db.as_ref())
            .await?;
        let is_ses = EmailProviderType::from_str(&provider.provider_type)
            .map(|t| t == EmailProviderType::Ses)
            .unwrap_or(false);
        let aws = if is_ses {
            Some(self.aws.for_provider(&provider, &domain.region).await?)
        } else {
            None
        };

        // Sending
        let mut sending = Vec::new();
        sending.push(if is_ses && provider.is_active {
            HealthCheck::new(
                "provider",
                "SES provider",
                CheckStatus::Pass,
                format!(
                    "Provider {} in {} is active",
                    provider.name, provider.region
                ),
            )
        } else {
            HealthCheck::new(
                "provider",
                "SES provider",
                CheckStatus::Fail,
                format!(
                    "Provider {} is {} and {}",
                    provider.name,
                    provider.provider_type,
                    if provider.is_active {
                        "active"
                    } else {
                        "deactivated"
                    }
                ),
            )
            .fix("Use an active AWS SES provider (Email › Providers)")
        });
        sending.push(match &email_domain {
            Some(d) if d.status == "verified" => HealthCheck::new(
                "domain_verified",
                "Domain verified",
                CheckStatus::Pass,
                format!("{} is verified for sending (DKIM and SPF)", d.domain),
            ),
            Some(d) => HealthCheck::new(
                "domain_verified",
                "Domain verified",
                CheckStatus::Fail,
                format!("{} is {}", d.domain, d.status),
            )
            .fix("Add the domain's DNS records and verify it under Email › Domains"),
            None => HealthCheck::new(
                "domain_verified",
                "Domain verified",
                CheckStatus::Fail,
                format!("Email domain {} no longer exists", domain.domain_id),
            ),
        });
        if let Some(aws) = &aws {
            sending.push(match aws.ses_account().await {
                Ok(account) if account.production_access => HealthCheck::new(
                    "sandbox",
                    "Production access",
                    CheckStatus::Pass,
                    quota_text("SES production access is enabled", &account),
                ),
                Ok(account) => HealthCheck::new(
                    "sandbox",
                    "Production access",
                    CheckStatus::Warn,
                    quota_text(
                        "The SES account is in the sandbox: it sends only to verified addresses \
                         and domains. Receiving and the round-trip test still work",
                        &account,
                    ),
                )
                .fix("Request production access in the SES console (Account dashboard)"),
                Err(error) => HealthCheck::new(
                    "sandbox",
                    "Production access",
                    CheckStatus::Unknown,
                    format!("Could not read the SES account: {error}"),
                ),
            });
        }

        // Events (delivered/bounced/complained)
        let events =
            vec![match (&provider.sns_topic_arn, provider.sns_subscription_confirmed_at) {
            (Some(_), Some(at)) => HealthCheck::new(
                "events",
                "Delivery, bounce and complaint events",
                CheckStatus::Pass,
                format!("Event tracking confirmed at {}", at.format("%Y-%m-%d %H:%M UTC")),
            ),
            (Some(_), None) => HealthCheck::new(
                "events",
                "Delivery, bounce and complaint events",
                CheckStatus::Warn,
                "Event tracking is set up but its SNS subscription was never confirmed".into(),
            )
            .fix("Run event tracking setup again on the provider once AWS can reach this instance"),
            (None, _) => HealthCheck::new(
                "events",
                "Delivery, bounce and complaint events",
                CheckStatus::Warn,
                "Event tracking is not set up, so bounces and complaints are not recorded".into(),
            )
            .fix("Set up event tracking on the provider (Email › Providers)"),
        }];

        // Receiving
        let mut receiving = Vec::new();
        let url_problem = unreachable_reason(webhook_url);
        receiving.push(match &url_problem {
            None => HealthCheck::new(
                "public_url",
                "AWS can reach Temps",
                CheckStatus::Pass,
                format!("Notifications are delivered to {webhook_url}"),
            ),
            Some(reason) => HealthCheck::new(
                "public_url",
                "AWS can reach Temps",
                CheckStatus::Fail,
                reason.clone(),
            )
            .fix("Settings › General: set the public URL to an HTTPS address reachable from the internet"),
        });
        if let Some(aws) = &aws {
            receiving.push(rule_check(aws.as_ref(), &domain).await);
            receiving.push(bucket_check(aws.as_ref(), &domain).await);
            receiving.push(subscription_check(aws.as_ref(), &domain, webhook_url).await);
        }
        receiving.push(self.mx_check(&domain).await);
        receiving.push(match domain.last_received_at {
            Some(at) => HealthCheck::new(
                "last_received",
                "Last mail received",
                CheckStatus::Pass,
                format!("{}", at.format("%Y-%m-%d %H:%M:%S UTC")),
            ),
            None => HealthCheck::new(
                "last_received",
                "Last mail received",
                CheckStatus::Unknown,
                "No mail received yet".into(),
            )
            .fix("Run the round-trip test, or send a message to an address on this domain"),
        });
        receiving.push(missed_mail_check(
            &super::recovery::status(self.db.as_ref(), &domain).await?,
            &domain,
            chrono::Utc::now(),
        ));
        if let Some(error) = &domain.last_error {
            receiving.push(
                HealthCheck::new("last_error", "Last error", CheckStatus::Warn, error.clone())
                    .fix("Fix the cause, then run setup again or wait for the next message"),
            );
        }

        let sections = vec![
            HealthSection {
                key: "sending",
                title: "Sending",
                checks: sending,
            },
            HealthSection {
                key: "events",
                title: "Events",
                checks: events,
            },
            HealthSection {
                key: "receiving",
                title: "Receiving",
                checks: receiving,
            },
        ];
        let overall = overall(&sections);
        Ok(HealthReport {
            inbound_domain_id,
            domain: domain.domain,
            overall,
            sections,
            checked_at: chrono::Utc::now(),
        })
    }

    async fn mx_check(&self, domain: &email_inbound_domains::Model) -> HealthCheck {
        let expected = ses_inbound_mx_host(&domain.region);
        let record = format!("{} MX 10 {expected}", domain.domain);
        match self.mx.mx_hosts(&domain.domain).await {
            Ok(hosts)
                if hosts
                    .first()
                    .is_some_and(|h| h.eq_ignore_ascii_case(&expected)) =>
            {
                HealthCheck::new(
                    "mx",
                    "MX record",
                    CheckStatus::Pass,
                    format!("{} delivers to {expected}", domain.domain),
                )
            }
            Ok(hosts) if hosts.is_empty() => HealthCheck::new(
                "mx",
                "MX record",
                CheckStatus::Fail,
                format!(
                    "{} has no MX record, so senders cannot deliver to it",
                    domain.domain
                ),
            )
            .fix(format!("Add this record at your DNS provider: {record}")),
            Ok(hosts) => HealthCheck::new(
                "mx",
                "MX record",
                CheckStatus::Fail,
                format!(
                    "{} delivers to {} first, not to SES",
                    domain.domain,
                    hosts.join(", ")
                ),
            )
            .fix(format!(
                "Make {record} the only (or lowest-preference) MX record"
            )),
            Err(error) => HealthCheck::new(
                "mx",
                "MX record",
                CheckStatus::Unknown,
                format!("MX lookup failed: {error}"),
            ),
        }
    }
}

/// Mail that reached the bucket but whose notification did not reach Temps.
fn missed_mail_check(
    recovery: &super::RecoveryStatus,
    domain: &email_inbound_domains::Model,
    now: temps_core::DBDateTime,
) -> HealthCheck {
    const KEY: &str = "missed_mail";
    const TITLE: &str = "Mail without a notification";
    let bucket = domain.bucket.as_deref().unwrap_or_default();
    let mut found = match (recovery.recovered, recovery.last_recovered_at) {
        (0, _) | (_, None) => "No message had to be recovered from the bucket".to_string(),
        (count, Some(at)) => format!(
            "{count} stored {} recovered from the bucket, the last at {}",
            if count == 1 {
                "message was"
            } else {
                "messages were"
            },
            at.format("%Y-%m-%d %H:%M UTC")
        ),
    };
    if recovery.waiting > 0 {
        found.push_str(&format!("; {} more waiting", recovery.waiting));
    }
    // Several can be wrong at once, and each needs its own fix.
    let mut problems: Vec<String> = Vec::new();
    let mut fixes: Vec<String> = Vec::new();
    if let Some(error) = &recovery.last_error {
        problems.push(format!(
            "{error}. Mail whose notification was lost is not found"
        ));
        fixes.push(format!(
            "Grant s3:ListBucket on s3://{bucket} to the provider's credentials if AWS refused \
             the call; Temps tries again every hour"
        ));
    }
    // Whatever else keeps the sweep from going on, it shows here.
    let since = recovery.last_swept_at.unwrap_or_else(|| {
        domain.created_at.max(
            domain
                .subscription_confirmed_at
                .unwrap_or(domain.created_at),
        )
    });
    let ready = domain.bucket.is_some() && domain.topic_arn.is_some();
    if ready && now - since > chrono::Duration::hours(super::recovery::OVERDUE_HOURS) {
        let last = match recovery.last_swept_at {
            Some(at) => format!("since {}", at.format("%Y-%m-%d %H:%M UTC")),
            None => "yet".to_string(),
        };
        problems.push(format!(
            "The bucket was not compared with the received mail {last}"
        ));
        fixes.push(
            "Temps compares at start and every hour, and goes on by itself. If this stays, look \
             for 'received mail without a notification' in the server's log"
                .to_string(),
        );
    }
    if recovery.unrecoverable > 0 {
        problems.push(format!(
            "{} stored in the bucket could not be taken in during the last {} days: {}",
            if recovery.unrecoverable == 1 {
                "1 message".to_string()
            } else {
                format!("{} messages", recovery.unrecoverable)
            },
            super::ingest::DEAD_RECEIPT_DAYS,
            recovery
                .unrecoverable_reason
                .as_deref()
                .unwrap_or("processing never finished"),
        ));
        fixes.push(format!(
            "Read them in s3://{bucket}, where each stays until {} days after it arrived. If AWS \
             refused the read, grant s3:GetObject on that bucket to the provider's credentials",
            domain.retention_days
        ));
    }
    if problems.is_empty() {
        return HealthCheck::new(KEY, TITLE, CheckStatus::Pass, found);
    }
    problems.push(found);
    HealthCheck::new(KEY, TITLE, CheckStatus::Warn, problems.join(". ")).fix(fixes.join(". "))
}

fn quota_text(prefix: &str, account: &crate::aws::SesAccountState) -> String {
    match (account.sent_last_24_hours, account.max_24_hour_send) {
        (Some(sent), Some(max)) => format!("{prefix} ({sent:.0} of {max:.0} sent in 24 h)"),
        _ => prefix.to_string(),
    }
}

async fn rule_check(aws: &dyn InboundAws, domain: &email_inbound_domains::Model) -> HealthCheck {
    const KEY: &str = "receipt_rule";
    const TITLE: &str = "Receipt rule active";
    let (Some(bucket), Some(topic)) = (&domain.bucket, &domain.topic_arn) else {
        return HealthCheck::new(KEY, TITLE, CheckStatus::Fail, "Setup did not finish".into())
            .fix("Run setup again");
    };
    match aws.active_rule_set().await {
        Err(error) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Fail,
            format!(
                "Region {} did not answer receipt-rule calls: {error}",
                domain.region
            ),
        )
        .fix("SES receives email only in some regions; use a provider in a region that receives email"),
        Ok(None) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Fail,
            format!("No receipt rule set is active in {}", domain.region),
        )
        .fix("Run setup again; it creates and activates Temps' rule set when none is active"),
        Ok(Some(set)) => match rule_reach(&set.rules, &domain.domain, bucket, topic) {
            RuleReach::Stored { rule, stopped } if stopped.is_empty() => HealthCheck::new(
                KEY,
                TITLE,
                CheckStatus::Pass,
                format!("Rule {rule} is enabled in the active set '{}'", set.name),
            ),
            RuleReach::Stored { rule, stopped } => {
                let list = stopped
                    .iter()
                    .map(|s| format!("{} (rule '{}')", s.address, s.rule))
                    .collect::<Vec<_>>()
                    .join(", ");
                HealthCheck::new(
                    KEY,
                    TITLE,
                    CheckStatus::Warn,
                    format!(
                        "Rule {rule} in the active set '{}' stores mail for {}, but mail to \
                         {list} stops at an earlier rule and never reaches Temps",
                        set.name, domain.domain
                    ),
                )
                .fix(format!(
                    "Move {rule} above those rules in '{}', or remove their Stop action if \
                     those addresses should reach Temps",
                    set.name
                ))
            }
            RuleReach::StoppedBy { rule } => HealthCheck::new(
                KEY,
                TITLE,
                CheckStatus::Fail,
                format!(
                    "Rule '{rule}' in the active set '{}' stops rule evaluation for {} before \
                     any rule stores the mail in {bucket}, so the mail never reaches Temps",
                    set.name, domain.domain
                ),
            )
            .fix(format!(
                "Move the rule that stores mail for {} above '{rule}' in '{}', or remove the \
                 Stop action from '{rule}'",
                domain.domain, set.name
            )),
            RuleReach::Missing => {
                let check = HealthCheck::new(
                    KEY,
                    TITLE,
                    CheckStatus::Fail,
                    format!(
                        "The active rule set '{}' has no enabled rule storing mail for {} in {bucket}",
                        set.name, domain.domain
                    ),
                );
                let mut pending = domain.clone();
                pending.status = status::AWAITING_RULE.to_string();
                pending.rule_set_owned_by_temps = false;
                pending.rule_set_name = Some(set.name.clone());
                match SetupService::manual_rule_for(&pending) {
                    Some(rule) if set.name != super::TEMPS_RULE_SET => {
                        check.fix(format!("Add the rule to your rule set: {}", rule.cli_command))
                    }
                    _ => check.fix("Run setup again to recreate the rule"),
                }
            }
        },
    }
}

async fn bucket_check(aws: &dyn InboundAws, domain: &email_inbound_domains::Model) -> HealthCheck {
    const KEY: &str = "bucket";
    const TITLE: &str = "SES may write to the bucket";
    let Some(bucket) = &domain.bucket else {
        return HealthCheck::new(KEY, TITLE, CheckStatus::Fail, "No bucket yet".into())
            .fix("Run setup again");
    };
    match aws.bucket_policy(bucket).await {
        Ok(Some(policy))
            if policy.contains("ses.amazonaws.com") && policy.contains("s3:PutObject") =>
        {
            HealthCheck::new(
                KEY,
                TITLE,
                CheckStatus::Pass,
                format!("s3://{bucket} lets SES store messages"),
            )
        }
        Ok(_) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Fail,
            format!("The policy of s3://{bucket} does not let SES write to it"),
        )
        .fix("Run setup again to restore the bucket policy"),
        Err(error) => HealthCheck::new(
            KEY,
            TITLE,
            if error.code.as_deref() == Some("NoSuchBucket") {
                CheckStatus::Fail
            } else {
                CheckStatus::Unknown
            },
            format!("Could not read the policy of s3://{bucket}: {error}"),
        )
        .fix("Run setup again; it recreates a missing bucket"),
    }
}

async fn subscription_check(
    aws: &dyn InboundAws,
    domain: &email_inbound_domains::Model,
    webhook_url: &str,
) -> HealthCheck {
    const KEY: &str = "subscription";
    const TITLE: &str = "Notifications subscribed";
    let Some(topic) = &domain.topic_arn else {
        return HealthCheck::new(KEY, TITLE, CheckStatus::Fail, "No SNS topic yet".into())
            .fix("Run setup again");
    };
    match aws.subscription_state(topic, webhook_url).await {
        Ok(SubscriptionState::Confirmed) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Pass,
            format!("{webhook_url} is a confirmed subscriber of {topic}"),
        ),
        Ok(SubscriptionState::PendingConfirmation) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Fail,
            format!(
                "The subscription of {webhook_url} is still pending confirmation: AWS could not \
                 reach it, or the confirmation request failed"
            ),
        )
        .fix("Make sure the URL is reachable from the internet, then run setup again"),
        Ok(SubscriptionState::Missing) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Fail,
            format!(
                "{topic} has no subscription for {webhook_url} (did this instance's public URL \
                 change?)"
            ),
        )
        .fix("Run setup again to subscribe the current URL"),
        Err(error) => HealthCheck::new(
            KEY,
            TITLE,
            CheckStatus::Unknown,
            format!("Could not list the subscriptions of {topic}: {error}"),
        ),
    }
}

fn overall(sections: &[HealthSection]) -> CheckStatus {
    let statuses: Vec<CheckStatus> = sections
        .iter()
        .flat_map(|s| s.checks.iter().map(|c| c.status))
        .collect();
    let known = statuses
        .iter()
        .copied()
        .filter(|s| *s != CheckStatus::Unknown)
        .max();
    known.unwrap_or(CheckStatus::Unknown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(statuses: &[CheckStatus]) -> HealthSection {
        HealthSection {
            key: "s",
            title: "S",
            checks: statuses
                .iter()
                .map(|s| HealthCheck::new("k", "K", *s, String::new()))
                .collect(),
        }
    }

    #[test]
    fn overall_is_the_worst_known_status() {
        assert_eq!(
            overall(&[section(&[CheckStatus::Pass, CheckStatus::Unknown])]),
            CheckStatus::Pass
        );
        assert_eq!(
            overall(&[
                section(&[CheckStatus::Pass]),
                section(&[CheckStatus::Warn, CheckStatus::Fail])
            ]),
            CheckStatus::Fail
        );
        assert_eq!(
            overall(&[section(&[CheckStatus::Unknown])]),
            CheckStatus::Unknown
        );
    }

    #[test]
    fn missed_mail_says_what_was_recovered_and_what_was_not() {
        use crate::services::RecoveryStatus;
        let now = chrono::Utc::now();
        let domain = email_inbound_domains::Model {
            id: 1,
            provider_id: 1,
            domain_id: 1,
            domain: "in.example.com".into(),
            region: "us-east-1".into(),
            status: status::ACTIVE.into(),
            last_error: None,
            rule_problem: None,
            rule_set_name: None,
            rule_name: "temps-inbound-1".into(),
            rule_set_owned_by_temps: true,
            bucket: Some("bucket-a".into()),
            topic_arn: Some("arn:aws:sns:us-east-1:123456789012:t".into()),
            subscription_confirmed_at: None,
            retention_days: 30,
            retention_reconcile_at: None,
            last_received_at: None,
            created_at: now,
            updated_at: now,
        };

        let quiet = missed_mail_check(&RecoveryStatus::default(), &domain, now);
        assert_eq!(quiet.status, CheckStatus::Pass);
        assert!(quiet.reason.starts_with("No message"), "{}", quiet.reason);

        let recovered = RecoveryStatus {
            recovered: 12,
            last_recovered_at: Some(now),
            waiting: 3,
            ..Default::default()
        };
        let check = missed_mail_check(&recovered, &domain, now);
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(check.reason.contains("12 stored messages were recovered"));
        assert!(check.reason.contains("3 more waiting"), "{}", check.reason);

        let failed = RecoveryStatus {
            unrecoverable: 2,
            unrecoverable_reason: Some("AccessDenied".into()),
            ..recovered
        };
        let check = missed_mail_check(&failed, &domain, now);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.reason.contains("2 messages stored"));
        assert!(check.reason.contains("AccessDenied"));
        assert!(check.reason.contains("12 stored messages were recovered"));
        assert!(check.fix.unwrap().contains("bucket-a"));

        let unlisted = RecoveryStatus {
            last_error: Some("Could not list".into()),
            ..Default::default()
        };
        let check = missed_mail_check(&unlisted, &domain, now);
        assert_eq!(check.status, CheckStatus::Warn);
        assert!(check.fix.unwrap().contains("s3:ListBucket"));

        // Runs are hourly: one that is late is normal, a sweep that stopped
        // is not, even when it never got to record why.
        let mut old = domain.clone();
        old.created_at = now - chrono::Duration::days(3);
        let never = missed_mail_check(&RecoveryStatus::default(), &old, now);
        assert_eq!(never.status, CheckStatus::Warn);
        for (hours, expected) in [(2, CheckStatus::Pass), (4, CheckStatus::Warn)] {
            let status = RecoveryStatus {
                last_swept_at: Some(now - chrono::Duration::hours(hours)),
                waiting: 500,
                ..Default::default()
            };
            let check = missed_mail_check(&status, &old, now);
            assert_eq!(check.status, expected, "{}", check.reason);
            assert!(check.reason.contains("500 more waiting"));
        }
        // One problem does not hide another.
        let both = RecoveryStatus {
            unrecoverable: 1,
            unrecoverable_reason: Some("no recipient".into()),
            last_swept_at: Some(now - chrono::Duration::hours(4)),
            ..Default::default()
        };
        let check = missed_mail_check(&both, &old, now);
        assert!(check.reason.contains("not compared"), "{}", check.reason);
        assert!(check.reason.contains("no recipient"), "{}", check.reason);

        let mut unfinished = old.clone();
        unfinished.bucket = None;
        let check = missed_mail_check(&RecoveryStatus::default(), &unfinished, now);
        assert_eq!(check.status, CheckStatus::Pass, "setup has not finished");
    }

    #[tokio::test]
    async fn an_earlier_stop_rule_fails_the_receipt_rule_check() {
        use crate::aws::ReceiptRuleSummary;
        use crate::services::test_support::{database, fixture, FakeAws, FakeFactory, FakeMx};

        let Some(test_db) = database().await else {
            return;
        };
        let db = test_db.db.clone();
        let fx = fixture(&db, None).await;
        let aws = FakeAws::default();
        let setup = SetupService::new(
            db.clone(),
            fx.provider_service.clone(),
            Arc::new(FakeFactory(aws.clone())),
            Arc::new(FakeMx::default()),
        );
        let domain = setup
            .apply(
                fx.email_domain.id,
                None,
                "https://temps.example.com/api/t/webhook/ses-inbound",
            )
            .await
            .unwrap()
            .domain;
        let check = rule_check(&aws, &domain).await;
        assert_eq!(check.status, CheckStatus::Pass, "{}", check.reason);

        // A rule that stops one address: the domain still receives, that
        // inbox does not.
        aws.state
            .lock()
            .unwrap()
            .rule_sets
            .get_mut(super::super::TEMPS_RULE_SET)
            .unwrap()
            .insert(
                0,
                ReceiptRuleSummary {
                    name: "drop-boss".into(),
                    enabled: true,
                    recipients: vec![format!("Boss@{}", domain.domain)],
                    s3_actions: vec![],
                    action_kinds: vec!["Stop".into()],
                },
            );
        let check = rule_check(&aws, &domain).await;
        assert_eq!(check.status, CheckStatus::Warn, "{}", check.reason);
        let text = format!("{} {}", check.reason, check.fix.clone().unwrap_or_default());
        assert!(text.contains(&format!("boss@{}", domain.domain)), "{text}");
        assert!(text.contains("drop-boss"), "{text}");

        // A catch-all rule that stops evaluation, ahead of Temps' rule.
        aws.state
            .lock()
            .unwrap()
            .rule_sets
            .get_mut(super::super::TEMPS_RULE_SET)
            .unwrap()
            .insert(
                0,
                ReceiptRuleSummary {
                    name: "drop-everything".into(),
                    enabled: true,
                    recipients: vec![],
                    s3_actions: vec![],
                    action_kinds: vec!["Stop".into()],
                },
            );
        let check = rule_check(&aws, &domain).await;
        assert_eq!(check.status, CheckStatus::Fail);
        assert!(check.reason.contains("drop-everything"), "{}", check.reason);
    }
}
