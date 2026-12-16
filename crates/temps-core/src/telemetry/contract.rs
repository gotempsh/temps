// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The property contract of each telemetry event: which keys it may carry and
//! which values each key may take, plus the keys no event may ever carry.
//!
//! This is the one place property vocabularies are documented. It serves
//! three purposes:
//!
//! - **Disclosure.** Settings › Telemetry lists, per event, every property and
//!   its allowed values, read from here, so what the page says is what the
//!   binary can send.
//! - **Enforcement.** The reporter calls [`TelemetryEvent::enforce_contract`]
//!   before an event leaves the process: a key the event does not declare, or
//!   an enum value outside its list, is dropped. A future call site that
//!   attaches something new fails closed instead of leaking it.
//! - **Tests.** Every typed event in [`super::usage`] is checked against its
//!   declaration.
//!
//! Events declared before this contract existed return `None` from
//! [`TelemetryEventKind::properties`]; for those only the global
//! [`FORBIDDEN_PROPERTY_KEYS`] check applies until they are catalogued.

use serde::{Deserialize, Serialize};

use super::usage::{
    DnsProviderKind, DnsRecordScopeLabel, HostnameModeLabel, PlacementLabel, SandboxBackendLabel,
    SandboxDestroyReason, SandboxEgressLabel, SandboxLifecycleLabel, SandboxOrigin, SandboxSeed,
    AGE_BUCKETS, COUNT_BUCKETS, TIMEOUT_BUCKETS,
};
use super::{TelemetryEvent, TelemetryEventKind};

/// Property keys no event may carry, whatever it declares. Matched exactly
/// and case-insensitively against each key. They name the kinds of value the
/// privacy contract rules out (identities, addresses, names, free text), so
/// even an undeclared legacy event cannot send them by accident.
pub const FORBIDDEN_PROPERTY_KEYS: &[&str] = &[
    "account_id",
    "domain",
    "email",
    "error",
    "error_message",
    "host",
    "hostname",
    "ip",
    "ip_address",
    "message",
    "name",
    "password",
    "path",
    "project_name",
    "repo",
    "repository",
    "secret",
    "service_name",
    "token",
    "url",
    "user_agent",
    "user_id",
    "username",
];

/// What kind of value a property holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TelemetryPropertyKind {
    /// One label from a fixed list.
    Enum,
    /// `true` or `false`.
    Boolean,
    /// A coarse band (`2-5`, `30m-2h`) from a fixed list, never the number.
    Bucket,
    /// A whole number.
    Count,
}

/// One property an event may carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetryPropertySpec {
    pub key: &'static str,
    pub kind: TelemetryPropertyKind,
    /// The allowed values of an `Enum` or `Bucket` property; empty for the
    /// other kinds.
    pub values: &'static [&'static str],
    /// What the property says, for the disclosure page.
    pub description: &'static str,
}

const fn enumerated(
    key: &'static str,
    values: &'static [&'static str],
    description: &'static str,
) -> TelemetryPropertySpec {
    TelemetryPropertySpec {
        key,
        kind: TelemetryPropertyKind::Enum,
        values,
        description,
    }
}

const fn bucket(
    key: &'static str,
    values: &'static [&'static str],
    description: &'static str,
) -> TelemetryPropertySpec {
    TelemetryPropertySpec {
        key,
        kind: TelemetryPropertyKind::Bucket,
        values,
        description,
    }
}

const fn boolean(key: &'static str, description: &'static str) -> TelemetryPropertySpec {
    TelemetryPropertySpec {
        key,
        kind: TelemetryPropertyKind::Boolean,
        values: &[],
        description,
    }
}

const fn count(key: &'static str, description: &'static str) -> TelemetryPropertySpec {
    TelemetryPropertySpec {
        key,
        kind: TelemetryPropertyKind::Count,
        values: &[],
        description,
    }
}

/// Wire labels of [`super::OperationFailureCode`], in declaration order.
pub const OPERATION_FAILURE_CODE_VALUES: &[&str] = &[
    "timeout",
    "dns_resolution",
    "network_connection",
    "tls",
    "authentication",
    "permission_denied",
    "not_found",
    "conflict",
    "rate_limited",
    "invalid_configuration",
    "unsupported_version",
    "disk_exhausted",
    "out_of_memory",
    "image_pull",
    "container_start",
    "no_eligible_node",
    "storage",
    "database",
    "cancelled",
    "challenge_validation",
    "unknown",
];

/// RAM bands of `capacity_tier` on instance events.
pub const CAPACITY_TIERS: &[&str] = &["xs", "small", "medium", "large", "xl", "xxl"];

const FAILURE_CODE: TelemetryPropertySpec = enumerated(
    "failure_code",
    OPERATION_FAILURE_CODE_VALUES,
    "Fixed class of the failure; the error message never leaves the server",
);
const CLASSIFIER_VERSION: TelemetryPropertySpec = count(
    "classifier_version",
    "Version of the failure classification",
);
const SANDBOX_LIFECYCLE: TelemetryPropertySpec = enumerated(
    "lifecycle",
    SandboxLifecycleLabel::VALUES,
    "Throwaway sandbox or long-lived workspace",
);
const SANDBOX_ORIGIN: TelemetryPropertySpec = enumerated(
    "origin",
    SandboxOrigin::VALUES,
    "Which path asked for the sandbox",
);
const SANDBOX_SEED: TelemetryPropertySpec = enumerated(
    "seed",
    SandboxSeed::VALUES,
    "What the work directory was seeded from",
);
const PLACEMENT: TelemetryPropertySpec = enumerated(
    "placement",
    PlacementLabel::VALUES,
    "Control plane or a worker node",
);
const DNS_PROVIDER: TelemetryPropertySpec =
    enumerated("provider", DnsProviderKind::VALUES, "DNS provider type");

const SANDBOX_CREATED: &[TelemetryPropertySpec] = &[
    enumerated("backend", SandboxBackendLabel::VALUES, "Isolation backend"),
    SANDBOX_LIFECYCLE,
    SANDBOX_ORIGIN,
    SANDBOX_SEED,
    boolean(
        "attached_to_project",
        "Whether the sandbox belongs to a project",
    ),
    PLACEMENT,
    enumerated(
        "egress",
        SandboxEgressLabel::VALUES,
        "Outbound network policy",
    ),
    bucket(
        "timeout_bucket",
        TIMEOUT_BUCKETS,
        "Configured idle timeout, as a band",
    ),
];

const SANDBOX_CREATE_FAILED: &[TelemetryPropertySpec] = &[
    SANDBOX_LIFECYCLE,
    SANDBOX_ORIGIN,
    SANDBOX_SEED,
    FAILURE_CODE,
    CLASSIFIER_VERSION,
];

const SANDBOX_DESTROYED: &[TelemetryPropertySpec] = &[
    SANDBOX_LIFECYCLE,
    enumerated(
        "reason",
        SandboxDestroyReason::VALUES,
        "Why the sandbox was removed",
    ),
    PLACEMENT,
    bucket(
        "age_bucket",
        AGE_BUCKETS,
        "How long the sandbox existed, as a band",
    ),
];

const DNS_PROVIDER_ADDED: &[TelemetryPropertySpec] = &[
    DNS_PROVIDER,
    enumerated(
        "record_scope",
        DnsRecordScopeLabel::VALUES,
        "Whole zones or a limited set of names",
    ),
];

const DNS_PROVIDER_VALIDATION_FAILED: &[TelemetryPropertySpec] =
    &[DNS_PROVIDER, FAILURE_CODE, CLASSIFIER_VERSION];

const DNS_MANAGED_DOMAIN_ADDED: &[TelemetryPropertySpec] = &[
    DNS_PROVIDER,
    boolean("auto_manage", "Temps creates records automatically"),
    boolean(
        "proxied_by_default",
        "New records go through the provider's proxy",
    ),
    boolean(
        "sync_generated_records",
        "Generated hostnames are written to the zone",
    ),
    enumerated(
        "hostname_mode",
        HostnameModeLabel::VALUES,
        "Generated hostname layout",
    ),
];

/// `instance_started` and `instance_heartbeat`: the existing counts plus the
/// feature inventory (one bucket per [`super::usage::FEATURE_INVENTORY_KEYS`] entry).
const INSTANCE_SNAPSHOT: &[TelemetryPropertySpec] = &[
    count("project_count", "Number of projects"),
    count("environment_count", "Number of environments"),
    count("service_count", "Number of managed services"),
    count("node_count", "Number of worker nodes"),
    boolean("has_git_provider", "At least one git provider is connected"),
    enumerated(
        "capacity_tier",
        CAPACITY_TIERS,
        "Host memory, as a coarse band",
    ),
    bucket("sandboxes_bucket", COUNT_BUCKETS, "Sandboxes not destroyed"),
    bucket("dns_providers_bucket", COUNT_BUCKETS, "DNS providers"),
    bucket(
        "dns_managed_domains_bucket",
        COUNT_BUCKETS,
        "Zones under DNS provider management",
    ),
    bucket("custom_domains_bucket", COUNT_BUCKETS, "Custom domains"),
    bucket("tls_certificates_bucket", COUNT_BUCKETS, "TLS certificates"),
    bucket("backup_schedules_bucket", COUNT_BUCKETS, "Backup schedules"),
    bucket("monitors_bucket", COUNT_BUCKETS, "Uptime monitors"),
    bucket("feature_flags_bucket", COUNT_BUCKETS, "Feature flags"),
    bucket("email_providers_bucket", COUNT_BUCKETS, "Email providers"),
    bucket("status_pages_bucket", COUNT_BUCKETS, "Status pages"),
    bucket(
        "ai_gateway_providers_bucket",
        COUNT_BUCKETS,
        "AI gateway provider keys",
    ),
    bucket(
        "oidc_providers_bucket",
        COUNT_BUCKETS,
        "OIDC sign-in providers",
    ),
    bucket(
        "git_providers_bucket",
        COUNT_BUCKETS,
        "Git provider connections",
    ),
];

impl TelemetryEventKind {
    /// Every property this event may carry, or `None` for an event declared
    /// before the contract existed (only [`FORBIDDEN_PROPERTY_KEYS`] applies
    /// to those). An empty slice means the event carries no properties.
    pub fn properties(&self) -> Option<&'static [TelemetryPropertySpec]> {
        match self {
            Self::InstanceStarted | Self::InstanceHeartbeat => Some(INSTANCE_SNAPSHOT),
            Self::SandboxCreated => Some(SANDBOX_CREATED),
            Self::SandboxCreateFailed => Some(SANDBOX_CREATE_FAILED),
            Self::SandboxDestroyed => Some(SANDBOX_DESTROYED),
            Self::SandboxFirstPreviewUrl
            | Self::FirstProjectCreated
            | Self::FirstGitProviderConnected
            | Self::FirstDeployAttempted => Some(&[]),
            Self::DnsProviderAdded => Some(DNS_PROVIDER_ADDED),
            Self::DnsProviderValidationFailed => Some(DNS_PROVIDER_VALIDATION_FAILED),
            Self::DnsManagedDomainAdded => Some(DNS_MANAGED_DOMAIN_ADDED),
            _ => None,
        }
    }

    /// Look an event up by its wire name.
    pub fn from_wire(name: &str) -> Option<Self> {
        Self::all()
            .iter()
            .copied()
            .find(|kind| kind.as_str() == name)
    }
}

/// What [`TelemetryEvent::enforce_contract`] removed, for a debug log line.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ContractViolations {
    /// Keys removed: forbidden, undeclared, or with a value outside the
    /// declared list or of the wrong type.
    pub dropped_keys: Vec<String>,
}

impl ContractViolations {
    pub fn is_empty(&self) -> bool {
        self.dropped_keys.is_empty()
    }
}

fn value_matches(spec: &TelemetryPropertySpec, value: &serde_json::Value) -> bool {
    match spec.kind {
        TelemetryPropertyKind::Enum | TelemetryPropertyKind::Bucket => value
            .as_str()
            .is_some_and(|label| spec.values.contains(&label)),
        TelemetryPropertyKind::Boolean => value.is_boolean(),
        TelemetryPropertyKind::Count => value.is_u64() || value.is_i64(),
    }
}

impl TelemetryEvent {
    /// Remove every property the event's contract does not allow, and return
    /// what was removed. Forbidden keys are removed from every event; an
    /// event with a declared contract also loses undeclared keys and values
    /// outside their declared list. Never adds or rewrites a value.
    pub fn enforce_contract(&mut self) -> ContractViolations {
        let specs = TelemetryEventKind::from_wire(&self.event_type).and_then(|k| k.properties());
        let mut violations = ContractViolations::default();
        self.properties.retain(|key, value| {
            let lowered = key.to_ascii_lowercase();
            let allowed = !FORBIDDEN_PROPERTY_KEYS.contains(&lowered.as_str())
                && match specs {
                    None => true,
                    Some(specs) => specs
                        .iter()
                        .find(|spec| spec.key == key)
                        .is_some_and(|spec| value_matches(spec, value)),
                };
            if !allowed {
                violations.dropped_keys.push(key.clone());
            }
            allowed
        });
        violations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::usage::*;
    use crate::telemetry::OperationFailureCode;
    use std::time::Duration;

    /// The closed values of one property, or `None` for a count (which the
    /// usage statistics never group by).
    fn closed_values(spec: &TelemetryPropertySpec) -> Option<(&'static str, Vec<&'static str>)> {
        match spec.kind {
            TelemetryPropertyKind::Enum | TelemetryPropertyKind::Bucket => {
                Some((spec.key, spec.values.to_vec()))
            }
            TelemetryPropertyKind::Boolean => Some((spec.key, vec!["false", "true"])),
            TelemetryPropertyKind::Count => None,
        }
    }

    /// The vocabularies the ingest service's `GET /v1/stats/usage` may
    /// return, as `telemetry-api/src/usage-contract.json` must contain them:
    /// every catalogued event's closed properties, the trigger and duration
    /// band added to the deploy events, and the feature-inventory bands.
    fn ingest_usage_contract() -> String {
        use std::collections::BTreeMap;
        let mut events: BTreeMap<&str, BTreeMap<&str, Vec<&str>>> = BTreeMap::new();
        for kind in TelemetryEventKind::all() {
            if matches!(
                kind,
                TelemetryEventKind::InstanceStarted | TelemetryEventKind::InstanceHeartbeat
            ) {
                continue;
            }
            let Some(specs) = kind.properties() else {
                continue;
            };
            let properties: BTreeMap<_, _> = specs.iter().filter_map(closed_values).collect();
            if !properties.is_empty() {
                events.insert(kind.as_str(), properties);
            }
        }
        let trigger = ("trigger", DeployTrigger::VALUES.to_vec());
        let duration = (
            "duration_bucket",
            crate::telemetry::DURATION_BUCKETS.to_vec(),
        );
        events.insert(
            TelemetryEventKind::DeployAttempted.as_str(),
            BTreeMap::from([trigger.clone()]),
        );
        events.insert(
            TelemetryEventKind::DeploySucceeded.as_str(),
            BTreeMap::from([trigger.clone(), duration.clone()]),
        );
        events.insert(
            TelemetryEventKind::DeployFailed.as_str(),
            BTreeMap::from([trigger, duration]),
        );
        let inventory: BTreeMap<&str, Vec<&str>> = INSTANCE_SNAPSHOT
            .iter()
            .filter(|spec| spec.kind == TelemetryPropertyKind::Bucket)
            .map(|spec| (spec.key, spec.values.to_vec()))
            .collect();
        let document = serde_json::json!({ "events": events, "inventory": inventory });
        serde_json::to_string_pretty(&document).unwrap() + "\n"
    }

    /// The ingest service returns only values listed in this file, so it must
    /// match the contract the binary enforces before sending.
    #[test]
    fn the_ingest_service_usage_contract_is_current() {
        let expected = ingest_usage_contract();
        let committed = include_str!("../../../../telemetry-api/src/usage-contract.json");
        assert!(
            committed == expected,
            "telemetry-api/src/usage-contract.json is stale; replace its contents with:\n{expected}"
        );
    }

    #[test]
    fn every_duration_band_is_listed() {
        for secs in [0, 9, 10, 59, 60, 299, 300, 1799, 1800, 7199, 7200, 86_400] {
            let label = crate::telemetry::duration_bucket(Duration::from_secs(secs));
            assert!(
                crate::telemetry::DURATION_BUCKETS.contains(&label),
                "{label}"
            );
        }
    }

    /// One instance of every typed event, so each is checked against its
    /// declaration.
    fn typed_events() -> Vec<TelemetryEvent> {
        vec![
            SandboxCreated {
                backend: SandboxBackendLabel::Microsandbox,
                lifecycle: SandboxLifecycleLabel::Ephemeral,
                origin: SandboxOrigin::ApplicationWorkspace,
                seed: SandboxSeed::Snapshot,
                attached_to_project: false,
                placement: PlacementLabel::ControlPlane,
                egress: SandboxEgressLabel::Internet,
                timeout_secs: 60,
            }
            .into(),
            SandboxCreateFailed {
                lifecycle: SandboxLifecycleLabel::Workspace,
                origin: SandboxOrigin::Api,
                seed: SandboxSeed::Empty,
                failure: OperationFailureCode::NoEligibleNode,
            }
            .into(),
            SandboxDestroyed {
                lifecycle: SandboxLifecycleLabel::Workspace,
                reason: SandboxDestroyReason::NodeEviction,
                placement: PlacementLabel::WorkerNode,
                age: Duration::from_secs(30),
            }
            .into(),
            TelemetryEvent::new(TelemetryEventKind::SandboxFirstPreviewUrl),
            DnsProviderAdded {
                provider: DnsProviderKind::PowerDns,
                record_scope: DnsRecordScopeLabel::WholeZone,
            }
            .into(),
            DnsProviderValidationFailed {
                provider: DnsProviderKind::Other,
                failure: OperationFailureCode::Timeout,
            }
            .into(),
            DnsManagedDomainAdded {
                provider: DnsProviderKind::Bunny,
                auto_manage: false,
                proxied_by_default: true,
                sync_generated_records: false,
                hostname_mode: HostnameModeLabel::Standard,
            }
            .into(),
            FeatureInventory {
                sandboxes: Some(1),
                dns_providers: Some(2),
                dns_managed_domains: Some(3),
                custom_domains: Some(4),
                tls_certificates: Some(5),
                backup_schedules: Some(6),
                monitors: Some(7),
                feature_flags: Some(8),
                email_providers: Some(9),
                status_pages: Some(10),
                ai_gateway_providers: Some(11),
                oidc_providers: Some(12),
                git_providers: Some(13),
            }
            .apply(
                TelemetryEvent::new(TelemetryEventKind::InstanceHeartbeat)
                    .with("project_count", 4)
                    .with("environment_count", 9)
                    .with("service_count", 2)
                    .with("node_count", 1)
                    .with("has_git_provider", true)
                    .with("capacity_tier", "medium"),
            ),
        ]
    }

    #[test]
    fn every_typed_event_satisfies_its_declared_contract() {
        for mut event in typed_events() {
            let kind = TelemetryEventKind::from_wire(&event.event_type).expect("known event");
            let specs = kind
                .properties()
                .unwrap_or_else(|| panic!("{} must declare its properties", event.event_type));
            let before = event.properties.clone();
            let violations = event.enforce_contract();
            assert!(
                violations.is_empty(),
                "{} dropped {:?}",
                event.event_type,
                violations.dropped_keys
            );
            assert_eq!(event.properties, before);
            // Every declared key is actually produced by the typed builder.
            for spec in specs {
                assert!(
                    event.properties.contains_key(spec.key),
                    "{} declares '{}' but never sends it",
                    event.event_type,
                    spec.key
                );
            }
        }
    }

    #[test]
    fn declared_keys_are_never_forbidden_and_enumerations_are_listed() {
        for kind in TelemetryEventKind::all() {
            let Some(specs) = kind.properties() else {
                continue;
            };
            let mut seen = std::collections::HashSet::new();
            for spec in specs {
                assert!(
                    !FORBIDDEN_PROPERTY_KEYS.contains(&spec.key),
                    "{} declares forbidden key '{}'",
                    kind.as_str(),
                    spec.key
                );
                assert!(
                    seen.insert(spec.key),
                    "{} repeats '{}'",
                    kind.as_str(),
                    spec.key
                );
                let enumerated = matches!(
                    spec.kind,
                    TelemetryPropertyKind::Enum | TelemetryPropertyKind::Bucket
                );
                assert_eq!(
                    enumerated,
                    !spec.values.is_empty(),
                    "{}.{}: enum and bucket properties list their values, others none",
                    kind.as_str(),
                    spec.key
                );
            }
        }
    }

    #[test]
    fn inventory_keys_are_all_declared_on_instance_events() {
        let specs = TelemetryEventKind::InstanceHeartbeat.properties().unwrap();
        for key in FEATURE_INVENTORY_KEYS {
            assert!(specs.iter().any(|spec| spec.key == *key), "{key}");
        }
    }

    #[test]
    fn failure_code_values_match_the_enum() {
        let labels: Vec<&str> = OperationFailureCode::all()
            .iter()
            .map(|code| code.as_str())
            .collect();
        assert_eq!(labels, OPERATION_FAILURE_CODE_VALUES);
    }

    #[test]
    fn undeclared_keys_and_out_of_list_values_are_dropped() {
        let mut event: TelemetryEvent = DnsProviderAdded {
            provider: DnsProviderKind::Cloudflare,
            record_scope: DnsRecordScopeLabel::Scoped,
        }
        .into();
        event = event
            .with("zone", "shop.example.test")
            .with("provider_count", 3);
        event
            .properties
            .insert("record_scope".into(), "app.example.test".into());
        let violations = event.enforce_contract();
        assert_eq!(event.properties.len(), 1);
        assert_eq!(event.properties["provider"], "cloudflare");
        let mut dropped = violations.dropped_keys;
        dropped.sort();
        assert_eq!(dropped, ["provider_count", "record_scope", "zone"]);
    }

    #[test]
    fn wrong_value_types_are_dropped() {
        let mut event = TelemetryEvent::new(TelemetryEventKind::InstanceHeartbeat)
            .with("project_count", "many")
            .with("has_git_provider", "yes")
            .with("node_count", 2);
        let violations = event.enforce_contract();
        assert_eq!(event.properties.len(), 1);
        assert_eq!(violations.dropped_keys.len(), 2);
    }

    #[test]
    fn forbidden_keys_are_dropped_even_from_uncatalogued_events() {
        let mut event = TelemetryEvent::new(TelemetryEventKind::DeployFailed)
            .with("failure_code", "timeout")
            .with("Hostname", "build.example.test")
            .with("email", "someone@example.test")
            .with("url", "https://example.test/repo");
        assert!(TelemetryEventKind::DeployFailed.properties().is_none());
        let violations = event.enforce_contract();
        assert_eq!(event.properties.len(), 1);
        assert_eq!(event.properties["failure_code"], "timeout");
        assert_eq!(violations.dropped_keys.len(), 3);
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("example.test"));
    }

    #[test]
    fn property_free_milestones_drop_anything_attached() {
        let mut event =
            TelemetryEvent::new(TelemetryEventKind::SandboxFirstPreviewUrl).with("port", 3000);
        event.enforce_contract();
        assert!(event.properties.is_empty());
    }

    #[test]
    fn from_wire_round_trips_every_event() {
        for kind in TelemetryEventKind::all() {
            assert_eq!(TelemetryEventKind::from_wire(kind.as_str()), Some(*kind));
        }
        assert_eq!(TelemetryEventKind::from_wire("not_an_event"), None);
    }
}
