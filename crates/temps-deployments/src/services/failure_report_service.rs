// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Builds and sends a deploy-failure report: a redacted, user-editable copy
//! of a failed deployment's build trace, either forwarded to the Temps team
//! or handed to the user to paste into a GitHub issue.
//!
//! Deliberately NOT built on `temps_core::telemetry` — that abstraction's
//! module docs explicitly forbid free-form user text in its payloads (see
//! `crates/temps-core/src/telemetry.rs`). This is a separate, synchronous,
//! always-user-initiated path: the caller gets a real success/failure
//! result (unlike telemetry's fire-and-forget model), and nothing is ever
//! sent without the user reviewing — and being free to edit — the exact
//! text first.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use temps_core::outbound::OutboundCall;
use temps_core::EncryptionService;
use temps_entities::deployment_jobs;
use thiserror::Error;
use tracing::error;

use super::log_redaction::{
    redact_common_secret_patterns, redact_known_secrets, redact_report_identifiers,
    redact_report_identifiers_with_pattern,
};
use super::sensitive_envelope::{self, SensitiveEnvelopeError};
use super::services::{DeploymentError, DeploymentService};

/// Central endpoint deploy-failure reports are POSTed to. Deliberately a
/// different path from `temps-product-telemetry`'s `DEFAULT_TELEMETRY_ENDPOINT` --
/// that pipeline never carries free text; this one only ever carries a
/// report the user reviewed and explicitly chose to send. Overridable via
/// `TEMPS_FAILURE_REPORT_ENDPOINT`, mirroring how `TEMPS_TELEMETRY_ENDPOINT`
/// already lets self-hosters point telemetry at their own ingest server.
pub const DEFAULT_FAILURE_REPORT_ENDPOINT: &str =
    "https://telemetry.temps.sh/v1/deploy-failure-reports";

/// How long the outbound report POST is allowed to take. This is a
/// synchronous, user-initiated action (the user is waiting on a "Send"
/// button), so the timeout is longer than telemetry's fire-and-forget one
/// but still bounded.
const SEND_TIMEOUT: Duration = Duration::from_secs(15);

/// Fields of `deployment_jobs.job_config` that may hold sensitive maps
/// sealed via `sensitive_envelope::write_sealed`. Not every job type writes
/// every field — `read_sealed_optional` treats a missing field as "none".
const SENSITIVE_JOB_CONFIG_FIELDS: &[&str] = &[
    "environment_variables",
    "remote_environment_variables",
    "secrets",
    "build_args",
    "environment_vars",
];

/// Largest `report_text` the central endpoint accepts. Mirrors
/// `MAX_REPORT_TEXT_CHARS` in `telemetry-api/src/routes/failure-reports.ts`,
/// which rejects anything longer with a 422. That check uses JavaScript's
/// `String.length`, i.e. UTF-16 code units, so the budget here is counted the
/// same way (a Rust `char` is never more than 2 units, so counting units is
/// the safe direction). Keep the two constants in sync.
pub const MAX_REPORT_TEXT_UTF16_UNITS: usize = 200_000;

const TRUNCATION_MARKER: &str = "[... earlier output truncated to fit the report size limit ...]\n";

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Bound `text` to [`MAX_REPORT_TEXT_UTF16_UNITS`], keeping the *end* of it:
/// the report is the concatenated trace of every job up to the failed one, so
/// the failure itself is always at the tail and the head is the part that can
/// be dropped. A truncation marker is prepended so the reader knows.
fn fit_report_text(text: &str) -> String {
    if utf16_len(text) <= MAX_REPORT_TEXT_UTF16_UNITS {
        return text.to_string();
    }

    let mut budget = MAX_REPORT_TEXT_UTF16_UNITS - utf16_len(TRUNCATION_MARKER);
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let units = ch.len_utf16();
        if units > budget {
            break;
        }
        budget -= units;
        start = idx;
    }

    // Prefer starting on a line boundary so the first kept line isn't a
    // fragment, as long as that costs at most one (typical) line.
    let tail = &text[start..];
    let tail = match tail.find('\n') {
        Some(nl) if nl < 1_000 => &tail[nl + 1..],
        _ => tail,
    };
    format!("{TRUNCATION_MARKER}{tail}")
}

/// Deployment job errors are often nested chains ("Job execution failed:
/// Failed to build image: Build failed: Build failed: Docker stream error:
/// ..."), which makes an unbounded GitHub issue title unreadable in a PR
/// list or notification. Cap it, breaking at a char boundary since these
/// messages can contain multi-byte output from arbitrary build tools.
const MAX_TITLE_ERROR_CHARS: usize = 80;

fn truncate_for_title(message: &str) -> String {
    let trimmed = message.trim();
    match trimmed.char_indices().nth(MAX_TITLE_ERROR_CHARS) {
        Some((byte_idx, _)) => format!("{}…", &trimmed[..byte_idx]),
        None => trimmed.to_string(),
    }
}

#[derive(Debug, Error)]
pub enum FailureReportError {
    #[error("Job '{job_id}' not found in deployment {deployment_id}")]
    JobNotFound { deployment_id: i32, job_id: String },

    #[error("Failed to read log for job '{job_id}': {reason}")]
    LogRead { job_id: String, reason: String },

    #[error("Failed to build failure-report HTTP client: {reason}")]
    HttpClient { reason: String },

    #[error("Failed to send failure report for deployment {deployment_id}: {reason}")]
    SendFailed { deployment_id: i32, reason: String },

    #[error("The failure report is empty; there is nothing to send")]
    EmptyReport,

    #[error("Deployment lookup failed: {0}")]
    Deployment(#[from] DeploymentError),

    #[error(
        "Cannot redact the failure report for deployment {deployment_id}: the stored '{field}' \
         of job '{job_id}' could not be read ({reason}), so its secret values are unknown"
    )]
    SecretsUnavailable {
        deployment_id: i32,
        job_id: String,
        field: String,
        reason: String,
    },

    #[error(
        "Outbound failure reporting is disabled on this instance (TEMPS_TELEMETRY opt-out); \
         no report was sent"
    )]
    ReportingDisabled,

    #[error(transparent)]
    PrivateServer(#[from] temps_core::outbound::OutboundBlocked),
}

/// A redacted, user-editable preview of a failed deployment's trace.
pub struct FailureReportPreview {
    pub redacted_log: String,
    pub error_message: Option<String>,
    /// Whether the "send to Temps" action should be offered at all. Mirrors
    /// the existing `TEMPS_TELEMETRY` opt-out — an operator who disabled all
    /// outbound reporting to Temps shouldn't have this action silently
    /// re-enable it. The GitHub-issue path is unaffected: nothing in that
    /// flow talks to a Temps server, only the user's own browser to GitHub.
    pub reporting_enabled: bool,
    pub failed_job_type: String,
    pub github_issue_title: String,
    pub github_issue_body: String,
}

#[derive(Serialize)]
struct FailureReportPayload<'a> {
    report_text: &'a str,
    temps_version: &'a str,
    project_id: i32,
    deployment_id: i32,
    failed_job_id: &'a str,
    failed_job_type: &'a str,
}

/// Error body of the central endpoint (`{"error": "..."}`, see
/// `telemetry-api/src/routes/failure-reports.ts`).
#[derive(Deserialize)]
struct CentralEndpointError {
    error: Option<String>,
}

#[derive(Clone)]
pub struct FailureReportService {
    deployment_service: Arc<DeploymentService>,
    log_service: Arc<temps_deployment_logs::LogService>,
    encryption_service: Arc<EncryptionService>,
    client: reqwest::Client,
    endpoint: String,
    /// Whether this instance may send reports outbound at all. Read once at
    /// construction from the same `TEMPS_TELEMETRY` opt-out the preview
    /// reports, and enforced in `send_report` so the opt-out holds for direct
    /// API callers, not only for clients that respect the preview's flag.
    reporting_enabled: bool,
}

impl FailureReportService {
    pub fn new(
        deployment_service: Arc<DeploymentService>,
        log_service: Arc<temps_deployment_logs::LogService>,
        encryption_service: Arc<EncryptionService>,
    ) -> Result<Self, FailureReportError> {
        #[allow(
            clippy::disallowed_methods,
            reason = "legacy runtime env config; follow-up: move to a DB-backed setting (P0.7 follow-up). TEMPS_FAILURE_REPORT_ENDPOINT"
        )]
        let endpoint = std::env::var("TEMPS_FAILURE_REPORT_ENDPOINT")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_FAILURE_REPORT_ENDPOINT.to_string());

        let client = temps_core::http_client::client_builder()
            .timeout(SEND_TIMEOUT)
            .user_agent(format!(
                "temps-failure-report/{}",
                env!("CARGO_PKG_VERSION")
            ))
            .build()
            .map_err(|e| FailureReportError::HttpClient {
                reason: e.to_string(),
            })?;

        Ok(Self {
            deployment_service,
            log_service,
            encryption_service,
            client,
            endpoint,
            reporting_enabled: Self::reporting_enabled_from_env(),
        })
    }

    /// Whether the operator has opted out of all outbound reporting to
    /// Temps. Mirrors `temps_product_telemetry::TelemetryService::enabled_from_env`
    /// exactly (same env var, same accepted opt-out values) rather than
    /// depending on that crate just for this one check.
    #[allow(
        clippy::disallowed_methods,
        reason = "legacy runtime env config; follow-up: move to a DB-backed setting (P0.7 follow-up). TEMPS_TELEMETRY"
    )]
    fn reporting_enabled_from_env() -> bool {
        match std::env::var("TEMPS_TELEMETRY") {
            Ok(v) => !matches!(
                v.trim().to_lowercase().as_str(),
                "0" | "false" | "off" | "no" | "disabled"
            ),
            Err(_) => true,
        }
    }

    /// Jobs for `deployment_id`, in execution order, up to and including
    /// `job_id`. Positional truncation (rather than comparing
    /// `execution_order` values, which can be `None`) since
    /// `get_deployment_jobs` already returns jobs ordered by
    /// `execution_order` ascending.
    async fn jobs_up_to(
        &self,
        project_id: i32,
        deployment_id: i32,
        job_id: &str,
    ) -> Result<Vec<deployment_jobs::Model>, FailureReportError> {
        let jobs = self
            .deployment_service
            // Not confined to an environment: `ApiKeyScope` refuses the
            // failure-report routes to environment keys.
            .get_deployment_jobs(project_id, deployment_id, None)
            .await?;

        let idx = jobs
            .iter()
            .position(|j| j.job_id == job_id)
            .ok_or_else(|| FailureReportError::JobNotFound {
                deployment_id,
                job_id: job_id.to_string(),
            })?;

        Ok(jobs[..=idx].to_vec())
    }

    /// Concatenated, redacted plain-text trace for the given failed job:
    /// every job's log up to and including it, each pass through both
    /// redaction layers.
    async fn build_redacted_log(
        &self,
        jobs: &[deployment_jobs::Model],
        secrets: &[String],
    ) -> Result<String, FailureReportError> {
        let mut combined = String::new();
        for job in jobs {
            // Not every job type writes a log file -- a job that finishes in
            // a handful of milliseconds without calling `log_service.log_*`
            // (e.g. PrepareSourceBundleJob) never creates one. That's not a
            // failure of this report: treat a missing log file as "no output
            // for this stage" and keep going, rather than aborting the whole
            // preview over one job's silence.
            let content = match self.log_service.get_log_tail(&job.log_id, 2_000).await {
                Ok(content) => content,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    "(no log output for this stage)".to_string()
                }
                Err(e) => {
                    return Err(FailureReportError::LogRead {
                        job_id: job.job_id.clone(),
                        reason: e.to_string(),
                    })
                }
            };
            let section = format!(
                "=== {} ({}) — {:?} (last 2000 log lines) ===\n{}\n\n",
                job.name, job.job_id, job.status, content
            );
            append_redacted_section(&mut combined, &section, jobs, secrets);
        }

        Ok(combined)
    }

    /// Build the redacted, editable preview shown to the user before they
    /// choose to send anything.
    ///
    /// When the known secrets cannot be read, the log and the job's error
    /// message are withheld rather than shown without exact-match redaction.
    /// The preview still answers, so the page can say why.
    pub async fn build_preview(
        &self,
        project_id: i32,
        deployment_id: i32,
        job_id: &str,
    ) -> Result<FailureReportPreview, FailureReportError> {
        let jobs = self.jobs_up_to(project_id, deployment_id, job_id).await?;
        // `jobs_up_to` ends at the requested job, so this only fails if that
        // invariant ever breaks; report it as the missing job it would be.
        let failed_job = jobs.last().ok_or_else(|| FailureReportError::JobNotFound {
            deployment_id,
            job_id: job_id.to_string(),
        })?;
        let failed_job_type = failed_job.job_type.clone();

        let (redacted_log, error_message) =
            match known_secret_values(&self.encryption_service, &jobs) {
                Ok(secrets) => (
                    self.build_redacted_log(&jobs, &secrets).await?,
                    failed_job
                        .error_message
                        .as_deref()
                        .map(|message| redact_outbound_text(message, &secrets, &jobs)),
                ),
                Err(error) => (
                    format!(
                        "[Log withheld from this report. {error}. Check that this instance still \
                         has the encryption key this deployment was created with.]"
                    ),
                    None,
                ),
            };

        let github_issue_title = format!(
            "Deploy failure: {}{}",
            failed_job.name,
            error_message
                .as_deref()
                .map(|m| format!(" — {}", truncate_for_title(m)))
                .unwrap_or_default()
        );
        let github_issue_body = format!(
            "**Temps version:** {}\n**Failed stage:** {} ({})\n{}\n\
             Paste your (redacted) deployment log below:\n\n```\n[paste here]\n```\n",
            env!("CARGO_PKG_VERSION"),
            failed_job.name,
            failed_job_type,
            "",
        );

        let github_issue_title = redact_job_identifiers(&github_issue_title, &jobs);
        let github_issue_body = redact_job_identifiers(&github_issue_body, &jobs);

        Ok(FailureReportPreview {
            redacted_log,
            error_message,
            reporting_enabled: Self::reporting_enabled_from_env()
                && !temps_core::outbound::is_private_server(),
            failed_job_type,
            github_issue_title,
            github_issue_body,
        })
    }

    /// Send a user-reviewed (and possibly user-edited) report. Re-applies
    /// secret and identifier redaction to whatever the client submits, including
    /// text added while editing the preview.
    ///
    /// Refused when the known secrets cannot be read: nothing could then check
    /// the submitted text for them, and this path is the one that leaves the box.
    pub async fn send_report(
        &self,
        project_id: i32,
        deployment_id: i32,
        job_id: &str,
        report_text: &str,
    ) -> Result<(), FailureReportError> {
        // Enforce the opt-out here, not just in the preview. `reporting_enabled`
        // was only used to decide whether the UI offered the action, so an
        // operator who set TEMPS_TELEMETRY=0 to stop all outbound reporting
        // could still have deployment logs POSTed to the central endpoint by
        // anyone with DeploymentsRead calling this route directly. The opt-out
        // has to hold at the point the request would actually leave the box.
        if !self.reporting_enabled {
            return Err(FailureReportError::ReportingDisabled);
        }

        let jobs = self.jobs_up_to(project_id, deployment_id, job_id).await?;
        // `jobs_up_to` ends at the requested job, so this only fails if that
        // invariant ever breaks; report it as the missing job it would be.
        let failed_job = jobs.last().ok_or_else(|| FailureReportError::JobNotFound {
            deployment_id,
            job_id: job_id.to_string(),
        })?;
        let secrets = known_secret_values(&self.encryption_service, &jobs)?;
        let safe_text = prepare_report_text(report_text, &secrets, &jobs)?;

        let payload = FailureReportPayload {
            report_text: &safe_text,
            temps_version: env!("CARGO_PKG_VERSION"),
            project_id,
            deployment_id,
            failed_job_id: &failed_job.job_id,
            failed_job_type: &failed_job.job_type,
        };

        post_report(&self.client, &self.endpoint, deployment_id, &payload).await
    }
}

/// Bound each accumulated section after redacting it, so neither the number
/// of stages nor a large log can grow the report without limit.
fn append_redacted_section(
    combined: &mut String,
    section: &str,
    jobs: &[deployment_jobs::Model],
    secrets: &[String],
) {
    let safe = redact_outbound_text(section, secrets, jobs);
    combined.push_str(&safe);
    *combined = fit_report_text(combined);
}

/// Complete secret values must be removed before identifiers can alter them.
fn redact_outbound_text(text: &str, secrets: &[String], jobs: &[deployment_jobs::Model]) -> String {
    let secrets_redacted = redact_common_secret_patterns(&redact_known_secrets(text, secrets));
    redact_job_identifiers(&secrets_redacted, jobs)
}

/// Exact repository identifiers may also be printed without a URL or slash.
fn redact_job_identifiers(text: &str, jobs: &[deployment_jobs::Model]) -> String {
    let mut values = std::collections::BTreeSet::new();
    for job in jobs {
        for data in [job.job_config.as_ref(), job.outputs.as_ref()]
            .into_iter()
            .flatten()
        {
            for key in [
                "repo_owner",
                "repo_name",
                "repository_owner",
                "repository_name",
            ] {
                if let Some(value) = data
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|value| !value.is_empty())
                {
                    values.insert(value);
                }
            }
        }
    }
    if values.is_empty() {
        return redact_report_identifiers(text);
    }
    let mut values: Vec<_> = values.into_iter().collect();
    values.sort_by_key(|value| std::cmp::Reverse(value.len()));
    let pattern = values
        .into_iter()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join("|");
    // Match existing markers whole so re-submitting a preview preserves them.
    // A single pass never matches text inserted by an earlier replacement.
    let pattern = format!(r"\[redacted\]|{pattern}");
    match regex::RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .size_limit(1024 * 1024)
        .build()
    {
        Ok(pattern) => redact_report_identifiers_with_pattern(text, Some(&pattern)),
        Err(_) => {
            "[Report withheld: repository identifier redaction exceeded safe pattern limits.]"
                .to_string()
        }
    }
}

/// Every known secret/env value configured for the jobs in `jobs` -- the
/// redaction set for [`redact_known_secrets`].
///
/// A sensitive field that cannot be read (a rotated encryption key, a corrupted
/// envelope) is an error, never an empty list: redacting against a partial set
/// would leave real secret values in the report with nothing to show for it.
fn known_secret_values(
    encryption_service: &Arc<EncryptionService>,
    jobs: &[deployment_jobs::Model],
) -> Result<Vec<String>, FailureReportError> {
    let mut values = Vec::new();
    for job in jobs {
        let Some(job_config) = job.job_config.as_ref() else {
            continue;
        };
        for field in SENSITIVE_JOB_CONFIG_FIELDS {
            let map = sensitive_envelope::read_sealed_optional(
                job_config,
                Some(encryption_service),
                field,
            )
            .map_err(|source| {
                // A JSON parse error can quote what it choked on, which here is
                // decrypted secret material, so only a decrypt failure's own
                // text is passed on.
                let reason = match source {
                    SensitiveEnvelopeError::Decrypt { reason, .. } => reason,
                    SensitiveEnvelopeError::Serialize(_)
                    | SensitiveEnvelopeError::Encrypt(_) => {
                        "the decrypted content is not a map of strings".to_string()
                    }
                };
                error!(
                    deployment_id = job.deployment_id,
                    job_id = %job.job_id,
                    field = %field,
                    reason = %reason,
                    "Withholding deployment log from failure report: stored secrets cannot be read for redaction"
                );
                FailureReportError::SecretsUnavailable {
                    deployment_id: job.deployment_id,
                    job_id: job.job_id.clone(),
                    field: field.to_string(),
                    reason,
                }
            })?
            .unwrap_or_default();
            values.extend(map.into_values());
        }
    }
    Ok(values)
}

/// Redact known secrets from user-submitted text, refuse a blank report and
/// bound the result to the endpoint's size limit.
///
/// The blank check has to run before truncation: `fit_report_text` prepends a
/// non-whitespace marker, which would make an oversized run of whitespace look
/// like content. The endpoint rejects a blank report with a 422, so it is
/// refused here with a message the user can act on.
fn prepare_report_text(
    report_text: &str,
    secrets: &[String],
    jobs: &[deployment_jobs::Model],
) -> Result<String, FailureReportError> {
    let redacted = redact_outbound_text(report_text, secrets, jobs);
    if redacted.trim().is_empty() {
        return Err(FailureReportError::EmptyReport);
    }
    Ok(fit_report_text(&redacted))
}

/// POST `payload` to the central endpoint. On a non-2xx answer the reason the
/// endpoint gave (its JSON `error` field) is carried into the error, because a
/// bare "422 Unprocessable Entity" is undiagnosable for a self-hoster with no
/// one to ask.
async fn post_report(
    client: &reqwest::Client,
    endpoint: &str,
    deployment_id: i32,
    payload: &FailureReportPayload<'_>,
) -> Result<(), FailureReportError> {
    temps_core::outbound::permit(OutboundCall::FailureReport)?;
    let response = client
        .post(endpoint)
        .json(payload)
        .send()
        .await
        .map_err(|e| FailureReportError::SendFailed {
            deployment_id,
            reason: e.to_string(),
        })?;

    let status = response.status();
    if status.is_success() {
        return Ok(());
    }

    let body = response.text().await.unwrap_or_default();
    let detail = serde_json::from_str::<CentralEndpointError>(&body)
        .ok()
        .and_then(|e| e.error)
        .filter(|e| !e.is_empty());
    let reason = match detail {
        Some(detail) => format!("central endpoint returned {status}: {detail}"),
        None => format!("central endpoint returned {status}"),
    };
    Err(FailureReportError::SendFailed {
        deployment_id,
        reason,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn complete_secrets_are_removed_before_overlapping_repository_names() {
        let jobs = [job_with_config(
            77,
            serde_json::json!({"repo_owner": "sample"}),
        )];
        let secret = "sample-super-secret-value".to_string();
        let input = format!("owner sample password {secret} Bearer sample_unknown_token_123");
        let prepared = prepare_report_text(&input, std::slice::from_ref(&secret), &jobs).unwrap();
        assert!(!prepared.contains("super-secret-value"), "{prepared}");
        assert!(!prepared.contains("unknown_token"), "{prepared}");
        assert!(!prepared.contains("sample"), "{prepared}");
        let mut preview = String::new();
        append_redacted_section(&mut preview, &input, &jobs, &[secret]);
        assert_eq!(preview, prepared);
    }

    #[test]
    fn whole_addresses_are_removed_before_overlapping_repository_names() {
        for (repository, address) in [
            ("internal", "service.internal"),
            ("255", "192.0.2.255"),
            ("sample.app.3d-viewer", "sample.app.3d-viewer"),
        ] {
            let jobs = [job_with_config(
                77,
                serde_json::json!({"repo_name": repository}),
            )];
            let input = format!("connection failed: {address}");
            let safe = prepare_report_text(&input, &[], &jobs).unwrap();
            assert_eq!(safe, "connection failed: [redacted]");
            let mut preview = String::new();
            append_redacted_section(&mut preview, &input, &jobs, &[]);
            assert_eq!(preview, safe);
        }
    }

    #[test]
    fn submitting_a_preview_preserves_existing_redaction_markers() {
        let jobs = [job_with_config(77, serde_json::json!({"repo_name": "e"}))];
        let input = "connection to https://service.example.invalid failed for e";
        let mut preview = String::new();
        append_redacted_section(&mut preview, input, &jobs, &[]);
        assert!(preview.contains("[redacted]"));
        let sent = prepare_report_text(&preview, &[], &jobs).unwrap();
        assert_eq!(sent, preview);
        assert!(!sent.contains("[r[redacted]"));
    }

    #[test]
    fn repository_replacement_does_not_rewrite_its_own_markers() {
        let job = job_with_config(77, serde_json::json!({"repo_owner": "e"}));
        assert_eq!(
            redact_job_identifiers("e", &[job.clone(), job]),
            "[redacted]"
        );
    }

    #[test]
    fn accumulated_log_sections_are_redacted_and_bounded() {
        let mut report = String::new();
        for _ in 0..3 {
            append_redacted_section(
                &mut report,
                &format!(
                    "{}\nclone sample-owner/sample-repo\n",
                    "x".repeat(MAX_REPORT_TEXT_UTF16_UNITS)
                ),
                &[],
                &[],
            );
            assert!(utf16_len(&report) <= MAX_REPORT_TEXT_UTF16_UNITS);
        }
        assert!(!report.contains("sample-owner"));
        assert!(report.ends_with("clone [redacted]\n"));
    }

    #[test]
    fn bare_repository_identifiers_are_redacted_even_when_short() {
        let mut job = job_with_config(77, serde_json::json!({"repo_owner": "ab"}));
        job.outputs = Some(serde_json::json!({"repo_name": "sample-app"}));
        let safe = redact_job_identifiers("owner ab repo sample-app failed", &[job]);
        assert_eq!(safe, "owner [redacted] repo [redacted] failed");
        let sent = prepare_report_text(
            "https://forge.example/sample/repository dev@example.invalid 192.0.2.4",
            &[],
            &[],
        )
        .unwrap();
        assert!(!sent.contains("sample"));
        assert!(!sent.contains("example"));
        assert!(!sent.contains("192.0.2"));
    }

    #[test]
    #[serial_test::serial(temps_telemetry_env)]
    fn reporting_enabled_defaults_on_and_honors_opt_out() {
        std::env::remove_var("TEMPS_TELEMETRY");
        assert!(FailureReportService::reporting_enabled_from_env());

        std::env::set_var("TEMPS_TELEMETRY", "0");
        assert!(!FailureReportService::reporting_enabled_from_env());
        std::env::remove_var("TEMPS_TELEMETRY");
    }

    /// The opt-out has to be enforced where the request would leave the box,
    /// not only where the UI decides whether to offer the button. Before this,
    /// TEMPS_TELEMETRY=0 only cleared a flag in the preview response, so any
    /// caller with DeploymentsRead could still POST deployment logs to the
    /// central endpoint by calling the send route directly.
    #[test]
    #[serial_test::serial(temps_telemetry_env)]
    fn send_report_is_refused_when_reporting_is_disabled() {
        // The construction path reads the same env var the preview reports, so
        // an instance built under the opt-out carries reporting_enabled = false.
        std::env::set_var("TEMPS_TELEMETRY", "0");
        let disabled = FailureReportService::reporting_enabled_from_env();
        std::env::remove_var("TEMPS_TELEMETRY");
        assert!(!disabled);

        // And that state maps to a refusal the client can render, not a 500.
        let problem: temps_core::problemdetails::Problem =
            FailureReportError::ReportingDisabled.into();
        use axum::response::IntoResponse;
        assert_eq!(
            problem.into_response().status(),
            axum::http::StatusCode::FORBIDDEN
        );
    }

    fn encryption_service(key: &str) -> Arc<EncryptionService> {
        Arc::new(EncryptionService::new(key).unwrap())
    }

    fn job_with_config(
        deployment_id: i32,
        job_config: serde_json::Value,
    ) -> deployment_jobs::Model {
        deployment_jobs::Model {
            id: 1,
            deployment_id,
            job_id: "build_image".to_string(),
            job_type: "BuildImageJob".to_string(),
            name: "Build Image".to_string(),
            description: None,
            dependencies: None,
            job_config: Some(job_config),
            outputs: None,
            status: temps_entities::types::JobStatus::Failure,
            log_id: "log".to_string(),
            error_message: None,
            started_at: None,
            finished_at: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            execution_order: Some(0),
        }
    }

    /// Collects what a `fmt` subscriber writes, so a test can assert a log line.
    #[derive(Clone, Default)]
    pub(crate) struct CapturedLogs(pub(crate) Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = Self;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Keep a second tracing dispatcher registered for the life of the test
    /// process, so a capture's scoped subscriber is never the only one.
    ///
    /// While exactly one dispatcher is registered, `tracing-core` computes the
    /// interest of a callsite that registers for the first time from the
    /// *registering thread's* default subscriber, and caches it for every
    /// thread. Other tests here reach the same `error!` on threads with no
    /// subscriber: when one of them registers it while the capture is the lone
    /// dispatcher, the cached answer is "never" and the capture records
    /// nothing. With a second dispatcher registered, `tracing-core` combines
    /// every registered dispatcher, under its lock, and each event is checked
    /// against the emitting thread's subscriber.
    pub(crate) fn keep_dispatchers_from_being_alone() {
        static SECOND_DISPATCHER: std::sync::OnceLock<tracing::Dispatch> =
            std::sync::OnceLock::new();
        SECOND_DISPATCHER
            .get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    }

    /// Falling back to an empty list here is how a rotated key put real secret
    /// values into a report with nothing to show that it happened.
    #[test]
    fn known_secret_values_fails_closed_and_logs_on_an_undecryptable_envelope() {
        let rotated_away =
            encryption_service("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let current =
            encryption_service("fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210");
        let secret = "super-secret-value";
        let mut config = serde_json::Map::new();
        sensitive_envelope::write_sealed(
            &mut config,
            rotated_away.as_ref(),
            "secrets",
            &std::collections::HashMap::from([("DB_PASSWORD".to_string(), secret.to_string())]),
        )
        .unwrap();
        let jobs = [job_with_config(77, serde_json::Value::Object(config))];

        keep_dispatchers_from_being_alone();
        let logs = CapturedLogs::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .finish();
        let result = tracing::subscriber::with_default(subscriber, || {
            // Recompute what a registration already in flight on another
            // thread cached against a lone dispatcher.
            tracing::callsite::rebuild_interest_cache();
            known_secret_values(&current, &jobs)
        });

        match result {
            Err(FailureReportError::SecretsUnavailable {
                deployment_id,
                job_id,
                field,
                ..
            }) => {
                assert_eq!(deployment_id, 77);
                assert_eq!(job_id, "build_image");
                assert_eq!(field, "secrets");
            }
            other => panic!("expected SecretsUnavailable, got {other:?}"),
        }

        let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("ERROR"), "{logged}");
        assert!(logged.contains("deployment_id=77"), "{logged}");
        assert!(!logged.contains(secret), "{logged}");
    }

    /// A value that parses as JSON but not as a string map decrypts fine, so the
    /// parse error is the only thing that could quote decrypted content.
    #[test]
    fn known_secret_values_does_not_echo_decrypted_content_when_it_cannot_parse() {
        let enc =
            encryption_service("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let secret = "super-secret-value";
        let ciphertext = enc
            .encrypt_string(&serde_json::json!(secret).to_string())
            .unwrap();
        let jobs = [job_with_config(
            77,
            serde_json::json!({ "secrets_encrypted": ciphertext }),
        )];

        let error = known_secret_values(&enc, &jobs).unwrap_err();

        assert!(
            matches!(error, FailureReportError::SecretsUnavailable { .. }),
            "{error:?}"
        );
        assert!(!format!("{error} {error:?}").contains(secret), "{error:?}");
    }

    #[test]
    fn known_secret_values_reads_sealed_and_legacy_plaintext_fields() {
        let enc =
            encryption_service("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef");
        let mut config = serde_json::Map::new();
        sensitive_envelope::write_sealed(
            &mut config,
            enc.as_ref(),
            "secrets",
            &std::collections::HashMap::from([("TOKEN".to_string(), "sealed".to_string())]),
        )
        .unwrap();
        config.insert(
            "build_args".to_string(),
            serde_json::json!({ "ARG": "legacy" }),
        );
        let jobs = [job_with_config(77, serde_json::Value::Object(config))];

        let mut values = known_secret_values(&enc, &jobs).unwrap();
        values.sort();

        assert_eq!(values, ["legacy", "sealed"]);
    }

    #[test]
    fn secrets_unavailable_maps_to_a_500_problem() {
        let problem: temps_core::problemdetails::Problem = FailureReportError::SecretsUnavailable {
            deployment_id: 77,
            job_id: "build_image".to_string(),
            field: "secrets".to_string(),
            reason: "decryption failed".to_string(),
        }
        .into();
        use axum::response::IntoResponse;
        assert_eq!(
            problem.into_response().status(),
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn truncate_for_title_passes_short_messages_through() {
        assert_eq!(
            truncate_for_title("build failed: exit code 1"),
            "build failed: exit code 1"
        );
    }

    #[test]
    fn truncate_for_title_caps_long_nested_error_chains() {
        let message = "Job execution failed: Failed to build image: Build failed: Build failed: \
             Docker stream error: process \"/bin/sh -c pnpm install --frozen-lockfile\" did not \
             complete successfully: exit code: 127";
        let truncated = truncate_for_title(message);
        assert!(truncated.chars().count() <= MAX_TITLE_ERROR_CHARS + 1);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn truncate_for_title_trims_whitespace() {
        assert_eq!(truncate_for_title("  padded  "), "padded");
    }

    #[test]
    fn fit_report_text_leaves_reports_within_the_limit_untouched() {
        let text = "a".repeat(MAX_REPORT_TEXT_UTF16_UNITS);
        assert_eq!(fit_report_text(&text), text);
    }

    /// The failure is at the end of the concatenated trace, so it is the head
    /// that must be dropped -- and the result has to fit the endpoint's limit.
    #[test]
    fn fit_report_text_keeps_the_tail_and_fits_the_limit() {
        let mut text = String::new();
        for i in 0..40_000 {
            text.push_str(&format!("build step {i}\n"));
        }
        text.push_str("ERROR: application failed health check");
        assert!(utf16_len(&text) > MAX_REPORT_TEXT_UTF16_UNITS);

        let fitted = fit_report_text(&text);
        assert!(utf16_len(&fitted) <= MAX_REPORT_TEXT_UTF16_UNITS);
        assert!(fitted.starts_with(TRUNCATION_MARKER));
        assert!(fitted.ends_with("ERROR: application failed health check"));
        assert!(!fitted.contains("build step 0\n"));
    }

    /// The endpoint measures UTF-16 code units (JS `String.length`), so a
    /// report of astral chars (2 units each) must be bounded by units, not by
    /// `chars().count()`, or it is still rejected.
    #[test]
    fn fit_report_text_counts_utf16_units_not_chars() {
        let text = "🚀".repeat(MAX_REPORT_TEXT_UTF16_UNITS / 2 + 10);
        assert!(text.chars().count() <= MAX_REPORT_TEXT_UTF16_UNITS);
        assert!(utf16_len(&text) > MAX_REPORT_TEXT_UTF16_UNITS);

        let fitted = fit_report_text(&text);
        assert!(utf16_len(&fitted) <= MAX_REPORT_TEXT_UTF16_UNITS);
    }

    #[test]
    fn prepare_report_text_refuses_blank_reports() {
        assert!(matches!(
            prepare_report_text("  \n\t ", &[], &[]),
            Err(FailureReportError::EmptyReport)
        ));
    }

    /// Truncation prepends a marker, so checking for blankness afterwards
    /// would let an oversized all-whitespace report through as "content".
    #[test]
    fn prepare_report_text_refuses_oversized_whitespace() {
        let blank = " \n".repeat(MAX_REPORT_TEXT_UTF16_UNITS);
        assert!(matches!(
            prepare_report_text(&blank, &[], &[]),
            Err(FailureReportError::EmptyReport)
        ));
    }

    #[test]
    fn prepare_report_text_redacts_then_bounds() {
        let secret = "s3cr3t-value-123".to_string();
        let text = format!("{}\nleaked {secret}", "line\n".repeat(60_000));
        let prepared = prepare_report_text(&text, std::slice::from_ref(&secret), &[]).unwrap();
        assert!(!prepared.contains(&secret));
        assert!(utf16_len(&prepared) <= MAX_REPORT_TEXT_UTF16_UNITS);
    }

    async fn serve_once(status: axum::http::StatusCode, body: &'static str) -> String {
        let app = axum::Router::new().route(
            "/v1/deploy-failure-reports",
            axum::routing::post(move || async move {
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/v1/deploy-failure-reports")
    }

    fn sample_payload() -> FailureReportPayload<'static> {
        FailureReportPayload {
            report_text: "boom",
            temps_version: "0.0.0",
            project_id: 1,
            deployment_id: 22,
            failed_job_id: "deploy_container",
            failed_job_type: "DeployContainerJob",
        }
    }

    /// Before, a 422 surfaced as just "central endpoint returned 422
    /// Unprocessable Entity" and the endpoint's own explanation was dropped.
    #[tokio::test]
    async fn post_report_carries_the_endpoints_rejection_reason() {
        let endpoint = serve_once(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"error":"report_text exceeds 200000 chars"}"#,
        )
        .await;

        let err = post_report(
            &temps_core::http_client::client(),
            &endpoint,
            22,
            &sample_payload(),
        )
        .await
        .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("422"), "{message}");
        assert!(
            message.contains("report_text exceeds 200000 chars"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn post_report_without_a_json_reason_still_reports_the_status() {
        let endpoint = serve_once(axum::http::StatusCode::BAD_GATEWAY, "<html>oops</html>").await;

        let err = post_report(
            &temps_core::http_client::client(),
            &endpoint,
            22,
            &sample_payload(),
        )
        .await
        .unwrap_err();
        assert!(err
            .to_string()
            .ends_with("central endpoint returned 502 Bad Gateway"));
    }

    #[tokio::test]
    async fn a_private_server_sends_no_report() {
        let endpoint = serve_once(axum::http::StatusCode::OK, "{}").await;
        let _private = temps_core::outbound::testing::private_server(true);
        let error = post_report(&reqwest::Client::new(), &endpoint, 22, &sample_payload())
            .await
            .unwrap_err();
        assert!(
            matches!(error, FailureReportError::PrivateServer(_)),
            "{error}"
        );
    }

    #[tokio::test]
    async fn post_report_succeeds_on_2xx() {
        let endpoint = serve_once(axum::http::StatusCode::CREATED, r#"{"ok":true}"#).await;
        post_report(
            &temps_core::http_client::client(),
            &endpoint,
            22,
            &sample_payload(),
        )
        .await
        .unwrap();
    }
}
