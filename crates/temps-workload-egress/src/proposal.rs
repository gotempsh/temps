// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! An allow-list proposed from what a workload was recorded connecting to.
//!
//! Restricting a workload that is already running needs a list of what it
//! uses. Its recorded connections are that list, as far as recording saw:
//! this groups them by destination, says which ones a rule already allows,
//! and says plainly what the list may be missing. **It only proposes.** An
//! operator picks the destinations and applies them, which adds allow rules
//! and nothing else: the workload's profile stays as it is until the
//! operator restricts it.
//!
//! Rules match addresses, not names (nothing that enforces them sees a
//! hostname), so a proposal is one address and port per rule, labelled with
//! the host it was recorded for. A host behind changing addresses will
//! outgrow its rules, and is reported.
//!
//! Bounded: the store groups the records and returns at most
//! [`MAX_DESTINATIONS`], over at most [`MAX_WINDOW_DAYS`] days, and one
//! request applies at most [`MAX_APPLIED`].

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use temps_entities::network_policy_rules;
use temps_network_policy::model::{profile_str, ParsedRule};
use temps_network_policy::service::{AllowedDestination, AllowedDestinations, EffectivePolicy};
use temps_network_policy::{NetworkPolicyError, NetworkPolicyService};
use temps_otel::types::{LogDestination, LogDestinationQuery};
use temps_workload::WorkloadRef;
use temps_workload_netpol::egress::record::MAX_RECORDED_HOST;
use utoipa::ToSchema;

use crate::adapter::{RecordedWorkload, WorkloadEgressAdapter};
use crate::error::EgressRecordingError;
use crate::service::{EgressRecordingService, EgressRecordingStatus};

/// How far back a proposal looks unless asked for less.
pub const MAX_WINDOW_DAYS: u32 = 30;
/// The most destinations a proposal lists, most used first.
pub const MAX_DESTINATIONS: usize = 500;
/// The most destinations one request applies.
pub const MAX_APPLIED: usize = 200;
/// Recording for less than this is reported as too short to trust: weekly
/// jobs have not run yet.
pub const TRUSTED_DAYS: i64 = 7;

/// Something the operator must know before relying on a proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProposalWarning {
    /// `recording_off`, `recording_not_working`, `recording_short`,
    /// `recording_start_unknown`, `node_not_recording`, `storage_full`,
    /// `list_truncated`, `changing_addresses`, `denied_by_rules`,
    /// `not_enforced`, `https_only` or `recording_and_restricting`.
    pub code: String,
    pub message: String,
}

impl ProposalWarning {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

/// One destination the workload connected to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct ProposedDestination {
    /// The host it asked for. Null when it connected to an address directly.
    #[schema(example = "api.example.com")]
    pub host: Option<String>,
    /// The address it connected to. Null when the record carries none: the
    /// destination is listed, and cannot be applied.
    #[schema(example = "203.0.113.7")]
    pub address: Option<String>,
    /// The port. Null when the record carries none: the destination cannot
    /// be applied.
    pub port: Option<u16>,
    pub connections: u64,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// An allow rule of the workload already covers it.
    pub already_allowed: bool,
    /// How many addresses `host` was seen at in this window. More than one
    /// usually means the address will change again.
    pub host_addresses: u32,
}

/// What a workload was recorded connecting to, as an allow-list to review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct EgressProposal {
    #[schema(example = "deployment")]
    pub subject_kind: String,
    pub subject_id: i64,
    pub project_id: Option<i32>,
    /// Recording is on now.
    pub recording: bool,
    /// Since when, when known.
    pub recording_since: Option<DateTime<Utc>>,
    /// Only connections after this are listed.
    pub window_start: DateTime<Utc>,
    /// The workload's egress profile now: `open`, `restricted` or `none`.
    /// Allow rules matter only once it is `restricted`.
    #[schema(example = "open")]
    pub egress_profile: String,
    /// Most used first.
    pub destinations: Vec<ProposedDestination>,
    /// More destinations were recorded than are listed.
    pub truncated: bool,
    pub warnings: Vec<ProposalWarning>,
}

/// A destination to allow, as the proposal listed it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DestinationToAllow {
    #[schema(value_type = String, example = "203.0.113.7")]
    pub address: IpAddr,
    #[schema(example = 443)]
    pub port: u16,
    /// Kept as the rule's description. Does not decide what is allowed.
    #[schema(example = "api.example.com")]
    pub host: Option<String>,
}

/// Proposes allow-lists and applies the ones an operator chose.
pub struct EgressProposalService {
    recording: Arc<EgressRecordingService>,
    policy: Arc<NetworkPolicyService>,
}

impl EgressProposalService {
    pub fn new(recording: Arc<EgressRecordingService>, policy: Arc<NetworkPolicyService>) -> Self {
        Self { recording, policy }
    }

    async fn workload(
        &self,
        subject: WorkloadRef,
    ) -> Result<
        (
            Arc<dyn WorkloadEgressAdapter>,
            RecordedWorkload,
            Vec<ProposalWarning>,
        ),
        EgressRecordingError,
    > {
        let adapter = self.recording.adapter(subject.kind)?;
        let workload = adapter
            .load(&[subject.id])
            .await?
            .into_iter()
            .find(|row| row.live)
            .ok_or_else(|| EgressRecordingError::NotFound {
                noun: adapter.noun(),
                id: subject.id.to_string(),
            })?;
        let notes = adapter.allow_list_notes(&workload).ok_or_else(|| {
            EgressRecordingError::NoAddressRules {
                noun: adapter.noun(),
                id: workload.public_id.clone(),
            }
        })?;
        Ok((adapter, workload, notes))
    }

    /// What `subject` was recorded connecting to over the last `days`
    /// (default and maximum [`MAX_WINDOW_DAYS`]). Changes nothing.
    pub async fn propose(
        &self,
        subject: WorkloadRef,
        days: Option<u32>,
    ) -> Result<EgressProposal, EgressRecordingError> {
        let (adapter, workload, notes) = self.workload(subject).await?;
        let noun = adapter.noun();
        let Some(store) = &self.recording.store else {
            return Err(EgressRecordingError::OtelUnavailable {
                noun,
                id: workload.public_id.clone(),
            });
        };
        let unreadable = |source| EgressRecordingError::Query {
            noun,
            id: workload.public_id.clone(),
            source,
        };
        let days = days.unwrap_or(MAX_WINDOW_DAYS).clamp(1, MAX_WINDOW_DAYS);
        let now = Utc::now();
        let window_start = now - Duration::days(i64::from(days));
        let query = |start_time| LogDestinationQuery {
            workload: subject,
            start_time,
            // One more than is listed, to know whether there are more.
            limit: MAX_DESTINATIONS as u32 + 1,
        };
        let mut recorded = store
            .destinations(query(window_start))
            .await
            .map_err(unreadable)?;
        let truncated = recorded.len() > MAX_DESTINATIONS;
        recorded.truncate(MAX_DESTINATIONS);

        let policy = self.effective(noun, &workload, subject).await?;
        let rules: Vec<ParsedRule> = policy
            .rules
            .iter()
            .filter_map(|row| ParsedRule::from_row(row).ok())
            .collect();
        let status = self.recording.status(&workload).await?;
        let recording_since = self.recording.recording_since(&workload).await?;
        // Recorded before recording was last turned on: it is listed, and says
        // nothing about how well the time since is covered.
        let mut first_seen = oldest(&recorded);
        if let (Some(first), Some(since)) = (first_seen, recording_since) {
            if first < since {
                let current = store.destinations(query(since)).await;
                first_seen = oldest(&current.map_err(unreadable)?);
            }
        }
        let storage_full = match workload.project_id {
            Some(project_id) => !store.admits(project_id).await.map_err(unreadable)?,
            None => false,
        };
        let destinations = destinations(&recorded, &rules);
        let mut warnings =
            recording_warnings(noun, &status, recording_since, first_seen, days, now);
        if storage_full {
            warnings.push(ProposalWarning::new(
                "storage_full",
                "The project's telemetry storage is full, so new connections are not recorded.",
            ));
        }
        if truncated {
            warnings.push(ProposalWarning::new(
                "list_truncated",
                format!(
                    "Only the {MAX_DESTINATIONS} most used destinations are listed. Look at fewer \
                     days, or allow address blocks instead."
                ),
            ));
        }
        let changing = destinations
            .iter()
            .filter(|d| d.host_addresses > 1)
            .filter_map(|d| d.host.as_deref())
            .collect::<BTreeSet<_>>()
            .len();
        if changing > 0 {
            warnings.push(ProposalWarning::new(
                "changing_addresses",
                format!(
                    "{changing} host(s) were reached at several addresses. Rules allow addresses, \
                     not names, so these hosts can stop working when their addresses change."
                ),
            ));
        }
        warnings.extend(denied_warning(&destinations, &rules));
        if !policy.enforcement.configured {
            warnings.push(ProposalWarning::new(
                "not_enforced",
                format!(
                    "Network policy is not in force everywhere this {noun} runs. {}",
                    policy
                        .enforcement
                        .reason
                        .as_deref()
                        .unwrap_or("No node enforces its network policy.")
                ),
            ));
        }
        warnings.extend(notes);
        Ok(EgressProposal {
            subject_kind: subject.kind.as_str().to_string(),
            subject_id: subject.id,
            project_id: workload.project_id,
            recording: workload.enabled,
            recording_since,
            window_start,
            egress_profile: profile_str(policy.profiles.egress).to_string(),
            destinations,
            truncated,
            warnings,
        })
    }

    async fn effective(
        &self,
        noun: &'static str,
        workload: &RecordedWorkload,
        subject: WorkloadRef,
    ) -> Result<EffectivePolicy, EgressRecordingError> {
        self.policy
            .effective(subject)
            .await
            .map_err(policy_error(noun, workload))
    }

    /// Lets `subject` reach the destinations an operator chose, one rule
    /// each, all or none. Destinations already allowed are skipped.
    pub async fn apply(
        &self,
        subject: WorkloadRef,
        chosen: Vec<DestinationToAllow>,
        created_by: Option<i32>,
    ) -> Result<AllowedDestinations, EgressRecordingError> {
        let (adapter, workload, _) = self.workload(subject).await?;
        let noun = adapter.noun();
        let invalid = |reason: String| EgressRecordingError::InvalidDestination {
            noun,
            id: workload.public_id.clone(),
            reason,
        };
        if chosen.is_empty() || chosen.len() > MAX_APPLIED {
            return Err(invalid(format!(
                "{} destinations chosen; choose 1 to {MAX_APPLIED}",
                chosen.len()
            )));
        }
        let destinations = chosen
            .into_iter()
            .map(|destination| {
                if let Some(host) = destination.host.as_deref() {
                    check_host(host).map_err(invalid)?;
                }
                Ok(AllowedDestination {
                    address: destination.address.to_canonical(),
                    port: destination.port,
                    description: Some(match destination.host {
                        Some(host) => format!("Recorded connections to {host}"),
                        None => "Recorded connections".to_string(),
                    }),
                })
            })
            .collect::<Result<Vec<_>, EgressRecordingError>>()?;
        self.policy
            .allow_destinations(subject, &destinations, created_by)
            .await
            .map_err(policy_error(noun, &workload))
    }
}

/// The description of a rule is shown wherever rules are: only what a
/// recorded host can be goes in it.
fn check_host(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > MAX_RECORDED_HOST {
        return Err(format!(
            "a host of {} bytes is outside 1..={MAX_RECORDED_HOST}",
            host.len()
        ));
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b':'))
    {
        return Err("a host has characters no hostname has".to_string());
    }
    Ok(())
}

fn policy_error(
    noun: &'static str,
    workload: &RecordedWorkload,
) -> impl FnOnce(NetworkPolicyError) -> EgressRecordingError {
    let id = workload.public_id.clone();
    move |source| EgressRecordingError::Policy { noun, id, source }
}

/// A deny rule wins over the allow rule a destination would get, so allowing
/// it changes nothing until the deny rule goes.
fn denied_warning(
    destinations: &[ProposedDestination],
    rules: &[ParsedRule],
) -> Option<ProposalWarning> {
    let denied = destinations
        .iter()
        .filter_map(|d| Some((d.address.as_deref()?.parse::<IpAddr>().ok()?, d.port?)))
        .filter(|(address, port)| rules.iter().any(|rule| rule.denies_egress(*address, *port)))
        .collect::<BTreeSet<_>>()
        .len();
    (denied > 0).then(|| {
        ProposalWarning::new(
            "denied_by_rules",
            format!(
                "{denied} destination(s) are blocked by a deny rule, which wins over allow rules. \
                 Delete the deny rule to let them through."
            ),
        )
    })
}

/// The recorded destinations as an operator reviews them, most used first.
fn destinations(recorded: &[LogDestination], rules: &[ParsedRule]) -> Vec<ProposedDestination> {
    // Different records can name one destination (an address asked for with
    // and without brackets, or as IPv4 inside IPv6): it is listed once.
    type Destination = (Option<String>, Option<IpAddr>, Option<u16>);
    let mut merged: BTreeMap<Destination, LogDestination> = BTreeMap::new();
    for row in recorded {
        let address = row
            .address
            .as_deref()
            .and_then(|value| value.parse::<IpAddr>().ok())
            .map(|address| address.to_canonical());
        let port = row
            .port
            .as_deref()
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port != 0);
        // An app that connects to an address "asks for" that address.
        let host = row
            .host
            .as_deref()
            .filter(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().is_err())
            .map(str::to_string);
        merged
            .entry((host, address, port))
            .and_modify(|seen| {
                seen.connections = seen.connections.saturating_add(row.connections);
                seen.first_seen = seen.first_seen.min(row.first_seen);
                seen.last_seen = seen.last_seen.max(row.last_seen);
            })
            .or_insert_with(|| row.clone());
    }
    let mut addresses: BTreeMap<String, BTreeSet<IpAddr>> = BTreeMap::new();
    for (host, address, _) in merged.keys() {
        if let (Some(host), Some(address)) = (host, address) {
            addresses.entry(host.clone()).or_default().insert(*address);
        }
    }
    let mut listed: Vec<_> = merged
        .into_iter()
        .map(|((host, address, port), row)| ProposedDestination {
            already_allowed: match (address, port) {
                (Some(address), Some(port)) => {
                    rules.iter().any(|rule| rule.allows_egress(address, port))
                }
                _ => false,
            },
            host_addresses: host
                .as_deref()
                .and_then(|host| addresses.get(host))
                .map_or(0, |seen| u32::try_from(seen.len()).unwrap_or(u32::MAX)),
            host,
            address: address.map(|address| address.to_string()),
            port,
            connections: row.connections,
            first_seen: row.first_seen,
            last_seen: row.last_seen,
        })
        .collect();
    // Stable: equally used destinations stay in name order.
    listed.sort_by_key(|destination| std::cmp::Reverse(destination.connections));
    listed
}

fn oldest(recorded: &[LogDestination]) -> Option<DateTime<Utc>> {
    recorded.iter().map(|d| d.first_seen).min()
}

/// Whether recording saw enough to trust the list.
fn recording_warnings(
    noun: &str,
    status: &EgressRecordingStatus,
    since: Option<DateTime<Utc>>,
    first_seen: Option<DateTime<Utc>>,
    window_days: u32,
    now: DateTime<Utc>,
) -> Vec<ProposalWarning> {
    if !status.enabled {
        return vec![ProposalWarning::new(
            "recording_off",
            format!(
                "Recording is off for this {noun}. The list holds only what was recorded before; \
                 anything it started using since is missing."
            ),
        )];
    }
    let mut warnings = Vec::new();
    if !status.configured {
        warnings.push(ProposalWarning::new(
            "recording_not_working",
            format!(
                "Recording is on but not working: {}.",
                status.reason.as_deref().unwrap_or("no reason reported")
            ),
        ));
    } else {
        let blind: Vec<&str> = status
            .nodes
            .iter()
            .filter(|node| !node.recording)
            .map(|node| node.node_name.as_str())
            .collect();
        if !blind.is_empty() {
            warnings.push(ProposalWarning::new(
                "node_not_recording",
                format!("Connections from {} are not recorded.", blind.join(", ")),
            ));
        }
    }
    let trusted = Duration::days(TRUSTED_DAYS);
    // What was recorded vouches for the time it covers: a workload that was
    // already running is recorded only from its next deployment on. A week's
    // window never holds a record a full week old, so it gets a day of slack.
    let slack = match i64::from(window_days) <= TRUSTED_DAYS {
        true => Duration::days(1),
        false => Duration::zero(),
    };
    let vouched = first_seen.is_some_and(|first| now - first >= trusted - slack);
    match since {
        Some(since) if now - since < trusted => warnings.push(ProposalWarning::new(
            "recording_short",
            format!(
                "Recorded for only {}. Wait {TRUSTED_DAYS} days so weekly jobs are included.",
                length(now - since)
            ),
        )),
        _ if i64::from(window_days) < TRUSTED_DAYS => warnings.push(ProposalWarning::new(
            "recording_short",
            format!(
                "Only the last {} are listed. Look at {TRUSTED_DAYS} days or more so weekly jobs \
                 are included.",
                length(Duration::days(i64::from(window_days)))
            ),
        )),
        _ if vouched => {}
        Some(_) => warnings.push(ProposalWarning::new(
            "recording_short",
            match first_seen {
                Some(first) => format!(
                    "The oldest connection listed is from {} ago. A running {noun} is recorded \
                     only from its next deployment on, so weekly jobs may be missing.",
                    length(now - first)
                ),
                None => format!(
                    "Nothing was recorded in this window. A running {noun} is recorded only from \
                     its next deployment on."
                ),
            },
        )),
        None => warnings.push(ProposalWarning::new(
            "recording_start_unknown",
            format!(
                "When recording started is unknown, and nothing older than {TRUSTED_DAYS} days \
                 was recorded in this window. Rarely used destinations may be missing."
            ),
        )),
    }
    warnings
}

/// `3 days`, `5 hours`, `less than an hour`.
fn length(duration: Duration) -> String {
    let plural = |n: i64, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    match (duration.num_days(), duration.num_hours()) {
        (0, hours) if hours < 1 => "less than an hour".to_string(),
        (0, hours) => plural(hours, "hour"),
        (days, _) => plural(days, "day"),
    }
}

/// The addresses and ports of `rules`, for the audit log.
pub(crate) fn describe_rules(rules: &[network_policy_rules::Model]) -> Vec<String> {
    rules
        .iter()
        .map(|rule| {
            format!(
                "{} {}/{}",
                rule.peer_ref,
                rule.protocol,
                rule.port_start.unwrap_or_default()
            )
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests;
