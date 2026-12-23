// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Request and response types of the receiving API.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use temps_email_tracking::SnsVerifier;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use crate::services::{
    CheckStatus, HealthReport, IngestQueue, MailboxService, ManualRule, MessageWithAttachments,
    PlannedChange, ProbeService, ProbeState, ProbeStatus, RuleSetPlan, SetupPlan, SetupService,
};
use crate::services::{
    HealthService, InboundStats, MessageSummary, SenderCount, VerdictCounts, VerdictFilter,
};
use temps_entities::{email_inbound_addresses, email_inbound_domains, email_inbound_unrouted};

pub struct InboundAppState {
    pub setup_service: Arc<SetupService>,
    pub mailbox_service: Arc<MailboxService>,
    pub health_service: Arc<HealthService>,
    pub stats_service: Arc<crate::services::InboundStatsService>,
    pub probe_service: Arc<ProbeService>,
    pub ingest_queue: Arc<IngestQueue>,
    pub sns_verifier: Arc<SnsVerifier>,
    pub config_service: Arc<temps_config::ConfigService>,
    pub audit_service: Arc<dyn temps_core::AuditLogger>,
    pub project_access_checker: Option<Arc<dyn temps_core::ProjectAccessChecker>>,
}

// ── Capability ──────────────────────────────────────────────────────────

/// Whether receiving is set up, so the console can onboard instead of
/// hiding the feature.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundCapabilityResponse {
    pub configured: bool,
    /// What is missing, when not configured.
    pub reason: Option<String>,
    /// Console path that fixes it.
    pub setup_path: Option<String>,
    pub receiving_domains: usize,
    pub active_domains: usize,
}

// ── Domains and setup ───────────────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema)]
pub struct InboundSetupPlanRequest {
    /// The verified email domain that should also receive.
    pub email_domain_id: i32,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct InboundSetupApplyRequest {
    pub email_domain_id: i32,
    /// Days to keep received mail, 1-365. Default 30.
    pub retention_days: Option<i32>,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateInboundDomainRequest {
    /// Days to keep received mail, 1-365.
    pub retention_days: i32,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct PlannedChangeResponse {
    pub resource: String,
    pub name: String,
    pub action: String,
}

impl From<PlannedChange> for PlannedChangeResponse {
    fn from(c: PlannedChange) -> Self {
        Self {
            resource: c.resource,
            name: c.name,
            action: c.action,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ReceiptRuleResponse {
    pub name: String,
    pub enabled: bool,
    pub recipients: Vec<String>,
    pub actions: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleSetPlanKind {
    /// No set is active: Temps creates its own and activates it.
    CreateAndActivate,
    /// Temps' own set is active: the rule is added to it.
    AddToTempsSet,
    /// The user's set is active: Temps leaves it alone; the user adds the rule.
    UserOwned,
    /// The active set could not be read; see blockers.
    Unknown,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RuleSetPlanResponse {
    pub kind: RuleSetPlanKind,
    pub name: Option<String>,
    /// Rules already in a user-owned set.
    pub existing_rules: Vec<ReceiptRuleResponse>,
    /// Whether Temps' rule is already in a user-owned set.
    pub rule_present: bool,
}

impl From<RuleSetPlan> for RuleSetPlanResponse {
    fn from(plan: RuleSetPlan) -> Self {
        match plan {
            RuleSetPlan::CreateAndActivate { name } => Self {
                kind: RuleSetPlanKind::CreateAndActivate,
                name: Some(name),
                existing_rules: Vec::new(),
                rule_present: false,
            },
            RuleSetPlan::AddToTempsSet { name } => Self {
                kind: RuleSetPlanKind::AddToTempsSet,
                name: Some(name),
                existing_rules: Vec::new(),
                rule_present: false,
            },
            RuleSetPlan::UserOwned {
                name,
                rules,
                rule_present,
            } => Self {
                kind: RuleSetPlanKind::UserOwned,
                name: Some(name),
                existing_rules: rules
                    .into_iter()
                    .map(|r| ReceiptRuleResponse {
                        name: r.name,
                        enabled: r.enabled,
                        recipients: r.recipients,
                        actions: r.action_kinds,
                    })
                    .collect(),
                rule_present,
            },
            RuleSetPlan::Unknown => Self {
                kind: RuleSetPlanKind::Unknown,
                name: None,
                existing_rules: Vec::new(),
                rule_present: false,
            },
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct MxRecordResponse {
    pub name: String,
    pub record_type: String,
    pub value: String,
    pub priority: u16,
}

/// Everything setup would change, and what blocks it. Nothing changes until
/// the user applies it.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundSetupPlanResponse {
    pub email_domain_id: i32,
    pub domain: String,
    pub provider_id: i32,
    pub region: String,
    pub webhook_url: String,
    pub bucket: Option<String>,
    pub topic_name: String,
    pub rule_name: String,
    pub rule_set: RuleSetPlanResponse,
    pub changes: Vec<PlannedChangeResponse>,
    /// The MX record the domain needs.
    pub mx_record: MxRecordResponse,
    /// The domain's MX hosts today, most preferred first.
    pub current_mx: Vec<String>,
    /// Problems that stop setup, each with its fix. Empty means it can run.
    pub blockers: Vec<String>,
    pub warnings: Vec<String>,
    /// IAM permissions the provider's credentials need for receiving.
    pub iam_policy: String,
    /// The receiving domain, if setup ran before.
    pub existing: Option<InboundDomainResponse>,
}

impl From<SetupPlan> for InboundSetupPlanResponse {
    fn from(plan: SetupPlan) -> Self {
        Self {
            mx_record: MxRecordResponse {
                name: plan.domain.clone(),
                record_type: "MX".into(),
                value: plan.mx_host.clone(),
                priority: 10,
            },
            email_domain_id: plan.email_domain_id,
            domain: plan.domain,
            provider_id: plan.provider_id,
            region: plan.region,
            webhook_url: plan.webhook_url,
            bucket: plan.bucket,
            topic_name: plan.topic_name,
            rule_name: plan.rule_name,
            rule_set: plan.rule_set.into(),
            changes: plan.changes.into_iter().map(Into::into).collect(),
            current_mx: plan.current_mx,
            blockers: plan.blockers,
            warnings: plan.warnings,
            iam_policy: plan.iam_policy,
            existing: plan.existing.map(InboundDomainResponse::from),
        }
    }
}

/// The rule for the user to add to their own active rule set.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct ManualRuleResponse {
    pub rule_set_name: String,
    pub rule_name: String,
    pub recipient: String,
    pub bucket: String,
    pub object_key_prefix: String,
    pub topic_arn: String,
    pub cli_command: String,
}

impl From<ManualRule> for ManualRuleResponse {
    fn from(r: ManualRule) -> Self {
        Self {
            rule_set_name: r.rule_set_name,
            rule_name: r.rule_name,
            recipient: r.recipient,
            bucket: r.bucket,
            object_key_prefix: r.object_key_prefix,
            topic_arn: r.topic_arn,
            cli_command: r.cli_command,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundDomainResponse {
    pub id: i32,
    pub email_domain_id: i32,
    pub provider_id: i32,
    pub domain: String,
    pub region: String,
    /// `pending`, `awaiting_rule` (add the rule to your rule set),
    /// `rule_blocked` (the rule exists but an earlier rule stops evaluation
    /// before it; `rule_problem` says which rule and how to fix it) or
    /// `active`.
    pub status: String,
    /// Why the last setup step failed.
    pub last_error: Option<String>,
    /// What in the active rule set keeps mail from Temps' rule and how to fix
    /// it: the rule that stops evaluation (`rule_blocked`), the rule already
    /// holding Temps' rule name (`awaiting_rule`), or, while `active`, the
    /// addresses an earlier rule stops. Kept when a later setup step fails.
    pub rule_problem: Option<String>,
    pub rule_set_name: Option<String>,
    pub rule_name: String,
    pub rule_set_owned_by_temps: bool,
    pub bucket: Option<String>,
    pub topic_arn: Option<String>,
    pub subscription_confirmed_at: Option<DateTime<Utc>>,
    pub retention_days: i32,
    pub last_received_at: Option<DateTime<Utc>>,
    /// The MX record the domain needs.
    pub mx_record: MxRecordResponse,
    /// Set while `status` is `awaiting_rule`.
    pub manual_rule: Option<ManualRuleResponse>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl From<email_inbound_domains::Model> for InboundDomainResponse {
    fn from(d: email_inbound_domains::Model) -> Self {
        let manual_rule = SetupService::manual_rule_for(&d).map(Into::into);
        Self {
            mx_record: MxRecordResponse {
                name: d.domain.clone(),
                record_type: "MX".into(),
                value: crate::services::ses_inbound_mx_host(&d.region),
                priority: 10,
            },
            id: d.id,
            email_domain_id: d.domain_id,
            provider_id: d.provider_id,
            domain: d.domain,
            region: d.region,
            status: d.status,
            last_error: d.last_error,
            rule_problem: d.rule_problem,
            rule_set_name: d.rule_set_name,
            rule_name: d.rule_name,
            rule_set_owned_by_temps: d.rule_set_owned_by_temps,
            bucket: d.bucket,
            topic_arn: d.topic_arn,
            subscription_confirmed_at: d.subscription_confirmed_at,
            retention_days: d.retention_days,
            last_received_at: d.last_received_at,
            manual_rule,
            created_at: d.created_at,
            updated_at: d.updated_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundDomainListResponse {
    pub data: Vec<InboundDomainResponse>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct DeleteInboundDomainResponse {
    /// AWS resources Temps left in place, for the user to remove if wanted.
    pub left_in_aws: Vec<String>,
}

// ── Health and round trip ───────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Pass,
    Warn,
    Fail,
    Unknown,
}

impl From<CheckStatus> for HealthStatus {
    fn from(s: CheckStatus) -> Self {
        match s {
            CheckStatus::Pass => Self::Pass,
            CheckStatus::Warn => Self::Warn,
            CheckStatus::Fail => Self::Fail,
            CheckStatus::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HealthCheckResponse {
    pub key: String,
    pub title: String,
    pub status: HealthStatus,
    pub reason: String,
    pub fix: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct HealthSectionResponse {
    pub key: String,
    pub title: String,
    pub checks: Vec<HealthCheckResponse>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundHealthResponse {
    pub inbound_domain_id: i32,
    pub domain: String,
    pub overall: HealthStatus,
    pub sections: Vec<HealthSectionResponse>,
    pub checked_at: DateTime<Utc>,
}

impl From<HealthReport> for InboundHealthResponse {
    fn from(r: HealthReport) -> Self {
        Self {
            inbound_domain_id: r.inbound_domain_id,
            domain: r.domain,
            overall: r.overall.into(),
            sections: r
                .sections
                .into_iter()
                .map(|s| HealthSectionResponse {
                    key: s.key.to_string(),
                    title: s.title.to_string(),
                    checks: s
                        .checks
                        .into_iter()
                        .map(|c| HealthCheckResponse {
                            key: c.key.to_string(),
                            title: c.title.to_string(),
                            status: c.status.into(),
                            reason: c.reason,
                            fix: c.fix,
                        })
                        .collect(),
                })
                .collect(),
            checked_at: r.checked_at,
        }
    }
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct HealthQuery {
    /// Skip the 60-second cache.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RoundTripState {
    Waiting,
    Received,
    Failed,
    TimedOut,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct RoundTripResponse {
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub recipient: String,
    pub state: RoundTripState,
    pub sent_at: Option<DateTime<Utc>>,
    pub received_at: Option<DateTime<Utc>>,
    pub latency_ms: Option<i64>,
    /// What happened; for a failure, where it stopped and what to check.
    pub detail: String,
}

impl From<ProbeStatus> for RoundTripResponse {
    fn from(p: ProbeStatus) -> Self {
        Self {
            id: p.id,
            inbound_domain_id: p.inbound_domain_id,
            recipient: p.recipient,
            state: match p.state {
                ProbeState::Waiting => RoundTripState::Waiting,
                ProbeState::Received => RoundTripState::Received,
                ProbeState::Failed => RoundTripState::Failed,
                ProbeState::TimedOut => RoundTripState::TimedOut,
            },
            sent_at: p.sent_at,
            received_at: p.received_at,
            latency_ms: p.latency_ms,
            detail: p.detail,
        }
    }
}

// ── Addresses ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateInboundAddressRequest {
    /// Project that owns the address's mail.
    pub project_id: i32,
    /// Part before `@`: letters, digits, `.`, `_`, `-`. Senders may add
    /// `+tag`, which routes here and is kept on the message.
    pub local_part: String,
    pub name: Option<String>,
    /// Announce spam and DMARC failures with `email.received` too. Default
    /// false. Mail failing the virus scan is never announced.
    #[serde(default)]
    pub deliver_suspicious: bool,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateInboundAddressRequest {
    /// New display name; an empty string clears it, absent keeps it.
    pub name: Option<String>,
    pub deliver_suspicious: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundAddressResponse {
    pub id: i32,
    pub inbound_domain_id: i32,
    pub project_id: i32,
    pub local_part: String,
    /// `local_part@domain`, when the domain is known.
    pub address: Option<String>,
    pub name: Option<String>,
    pub deliver_suspicious: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl InboundAddressResponse {
    pub fn new(a: email_inbound_addresses::Model, domain: Option<&str>) -> Self {
        Self {
            address: domain.map(|d| format!("{}@{d}", a.local_part)),
            id: a.id,
            inbound_domain_id: a.inbound_domain_id,
            project_id: a.project_id,
            local_part: a.local_part,
            name: a.name,
            deliver_suspicious: a.deliver_suspicious,
            created_at: a.created_at,
            updated_at: a.updated_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundAddressListResponse {
    pub data: Vec<InboundAddressResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
    pub total_pages: u64,
}

#[derive(Debug, Deserialize, IntoParams)]
pub struct AddressListQuery {
    pub inbound_domain_id: Option<i32>,
    pub project_id: Option<i32>,
    /// Page number, from 1. Default 1.
    pub page: Option<u64>,
    /// Items per page. Default 20, max 100.
    pub page_size: Option<u64>,
}

// ── Messages ────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, IntoParams)]
pub struct MessageListQuery {
    pub project_id: Option<i32>,
    pub inbound_domain_id: Option<i32>,
    pub address_id: Option<i32>,
    /// Substring of the sender address.
    pub from: Option<String>,
    /// Catch up from a message: only messages stored after this one, oldest
    /// first. Pass the last message you handled; `page` is ignored. For an
    /// agent that polls, or that missed `email.received` events while down.
    pub after: Option<Uuid>,
    /// Only messages with these SES verdicts.
    pub verdict: Option<InboundVerdictFilter>,
    /// Page number, from 1. Default 1.
    pub page: Option<u64>,
    /// Items per page. Default 20, max 100.
    pub page_size: Option<u64>,
}

/// Filter received mail by SES' checks. A check that did not run or was
/// not reported never counts as failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InboundVerdictFilter {
    /// Failed the spam, virus or DMARC check.
    Suspicious,
    /// Failed none of the spam, virus and DMARC checks.
    Clean,
    Spam,
    Virus,
    DmarcFail,
    SpfFail,
    DkimFail,
}

impl From<InboundVerdictFilter> for VerdictFilter {
    fn from(filter: InboundVerdictFilter) -> Self {
        match filter {
            InboundVerdictFilter::Suspicious => Self::Suspicious,
            InboundVerdictFilter::Clean => Self::Clean,
            InboundVerdictFilter::Spam => Self::Spam,
            InboundVerdictFilter::Virus => Self::Virus,
            InboundVerdictFilter::DmarcFail => Self::DmarcFail,
            InboundVerdictFilter::SpfFail => Self::SpfFail,
            InboundVerdictFilter::DkimFail => Self::DkimFail,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundMessageSummaryResponse {
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub address_id: Option<i32>,
    pub project_id: i32,
    pub recipient: String,
    pub plus_tag: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub subject: Option<String>,
    pub size_bytes: i64,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub received_at: DateTime<Utc>,
}

impl From<MessageSummary> for InboundMessageSummaryResponse {
    fn from(m: MessageSummary) -> Self {
        Self {
            id: m.id,
            inbound_domain_id: m.inbound_domain_id,
            address_id: m.address_id,
            project_id: m.project_id,
            recipient: m.recipient,
            plus_tag: m.plus_tag,
            from_address: m.from_address,
            from_name: m.from_name,
            subject: m.subject,
            size_bytes: m.size_bytes,
            spam_verdict: m.spam_verdict,
            virus_verdict: m.virus_verdict,
            dmarc_verdict: m.dmarc_verdict,
            spf_verdict: m.spf_verdict,
            dkim_verdict: m.dkim_verdict,
            received_at: m.received_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundMessageListResponse {
    pub data: Vec<InboundMessageSummaryResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
    pub total_pages: u64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundAttachmentResponse {
    pub id: i32,
    pub filename: Option<String>,
    pub content_type: String,
    pub content_id: Option<String>,
    pub size_bytes: i64,
    /// API path that downloads it.
    pub download_path: String,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundMessageResponse {
    pub id: Uuid,
    pub inbound_domain_id: i32,
    pub address_id: Option<i32>,
    pub project_id: i32,
    pub recipient: String,
    pub plus_tag: Option<String>,
    pub message_id_header: Option<String>,
    pub in_reply_to: Option<String>,
    pub from_address: String,
    pub from_name: Option<String>,
    pub reply_to: Option<String>,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: Option<String>,
    pub text_body: Option<String>,
    /// The sender's HTML, unsanitised: render it only in a sandboxed frame.
    pub html_body: Option<String>,
    /// A body was cut at 256 KB; the full message stays in S3.
    pub body_truncated: bool,
    pub size_bytes: i64,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub spf_verdict: Option<String>,
    pub dkim_verdict: Option<String>,
    pub dmarc_verdict: Option<String>,
    pub attachments: Vec<InboundAttachmentResponse>,
    pub received_at: DateTime<Utc>,
}

fn string_list(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

impl From<MessageWithAttachments> for InboundMessageResponse {
    fn from(full: MessageWithAttachments) -> Self {
        let m = full.message;
        Self {
            attachments: full
                .attachments
                .into_iter()
                .map(|a| InboundAttachmentResponse {
                    download_path: format!(
                        "/api/email-inbound/messages/{}/attachments/{}",
                        m.id, a.id
                    ),
                    id: a.id,
                    filename: a.filename,
                    content_type: a.content_type,
                    content_id: a.content_id,
                    size_bytes: a.size_bytes,
                })
                .collect(),
            to: string_list(&m.to_addresses),
            cc: string_list(&m.cc_addresses),
            id: m.id,
            inbound_domain_id: m.inbound_domain_id,
            address_id: m.address_id,
            project_id: m.project_id,
            recipient: m.recipient,
            plus_tag: m.plus_tag,
            message_id_header: m.message_id_header,
            in_reply_to: m.in_reply_to,
            from_address: m.from_address,
            from_name: m.from_name,
            reply_to: m.reply_to,
            subject: m.subject,
            text_body: m.text_body,
            html_body: m.html_body,
            body_truncated: m.body_truncated,
            size_bytes: m.size_bytes,
            spam_verdict: m.spam_verdict,
            virus_verdict: m.virus_verdict,
            spf_verdict: m.spf_verdict,
            dkim_verdict: m.dkim_verdict,
            dmarc_verdict: m.dmarc_verdict,
            received_at: m.received_at,
        }
    }
}

// ── Unrouted log ────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, IntoParams)]
pub struct PageQuery {
    pub page: Option<u64>,
    pub page_size: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UnroutedMailResponse {
    pub id: i64,
    pub recipient: String,
    pub from_address: String,
    pub subject: Option<String>,
    pub spam_verdict: Option<String>,
    pub virus_verdict: Option<String>,
    pub received_at: DateTime<Utc>,
}

impl From<email_inbound_unrouted::Model> for UnroutedMailResponse {
    fn from(u: email_inbound_unrouted::Model) -> Self {
        Self {
            id: u.id,
            recipient: u.recipient,
            from_address: u.from_address,
            subject: u.subject,
            spam_verdict: u.spam_verdict,
            virus_verdict: u.virus_verdict,
            received_at: u.received_at,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct UnroutedMailListResponse {
    pub data: Vec<UnroutedMailResponse>,
    pub page: u64,
    pub page_size: u64,
    pub total: u64,
    pub total_pages: u64,
}

// ── Stats ───────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
pub struct InboundStatsQuery {
    pub project_id: Option<i32>,
    pub inbound_domain_id: Option<i32>,
    pub address_id: Option<i32>,
    /// Days to cover, ending today (UTC). Default 30, max 90.
    pub days: Option<u32>,
}

/// Received mail by SES verdict. `suspicious` is mail that failed the spam,
/// virus or DMARC check.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundVerdictCountsResponse {
    pub received: i64,
    pub suspicious: i64,
    pub spam: i64,
    pub virus: i64,
    pub dmarc_fail: i64,
    pub spf_fail: i64,
    pub dkim_fail: i64,
}

impl From<VerdictCounts> for InboundVerdictCountsResponse {
    fn from(c: VerdictCounts) -> Self {
        Self {
            received: c.received,
            suspicious: c.suspicious,
            spam: c.spam,
            virus: c.virus,
            dmarc_fail: c.dmarc_fail,
            spf_fail: c.spf_fail,
            dkim_fail: c.dkim_fail,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundDailyCountResponse {
    /// Start of the UTC day.
    pub day: DateTime<Utc>,
    pub received: i64,
    pub suspicious: i64,
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundSenderCountResponse {
    /// The sender address' domain, lowercase.
    pub domain: String,
    pub received: i64,
    pub suspicious: i64,
    pub spf_fail: i64,
    pub dkim_fail: i64,
    pub dmarc_fail: i64,
}

impl From<SenderCount> for InboundSenderCountResponse {
    fn from(s: SenderCount) -> Self {
        Self {
            domain: s.domain,
            received: s.received,
            suspicious: s.suspicious,
            spf_fail: s.spf_fail,
            dkim_fail: s.dkim_fail,
            dmarc_fail: s.dmarc_fail,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, ToSchema)]
pub struct InboundStatsResponse {
    /// Start of the window: midnight UTC, `days - 1` days before today.
    pub since: DateTime<Utc>,
    pub days: u32,
    pub totals: InboundVerdictCountsResponse,
    /// One entry per day, oldest first, zero on days without mail.
    pub daily: Vec<InboundDailyCountResponse>,
    /// The ten busiest sender domains, most mail first.
    pub senders: Vec<InboundSenderCountResponse>,
    /// Mail to addresses nobody created, within the window and the 7 days
    /// the unrouted log keeps. `null` when the request filters by project or
    /// address, or the caller may not read receiving domains.
    pub unrouted: Option<u64>,
}

impl From<InboundStats> for InboundStatsResponse {
    fn from(s: InboundStats) -> Self {
        Self {
            since: s.since,
            days: s.days,
            totals: s.totals.into(),
            daily: s
                .daily
                .into_iter()
                .map(|d| InboundDailyCountResponse {
                    day: d.day,
                    received: d.received,
                    suspicious: d.suspicious,
                })
                .collect(),
            senders: s.senders.into_iter().map(Into::into).collect(),
            unrouted: s.unrouted,
        }
    }
}
