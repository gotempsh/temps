// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Typed product-usage events and the closed vocabularies their properties
//! use.
//!
//! Each event here is a struct whose fields are closed enums, booleans or raw
//! numbers that are bucketed on conversion, so a call site cannot attach a
//! name, a hostname or an error message: there is no field to put it in. The
//! conversion `impl From<..> for TelemetryEvent` is the only place a property
//! key is spelled, and [`super::contract`] declares the same keys and values
//! for the disclosure page and for the reporter's allowlist check.
//!
//! **Wire values are a contract.** Dashboards group by them, so a value is
//! never renamed or reused for a different meaning; add a new one instead.

use std::time::Duration;

use super::{OperationFailureCode, TelemetryEvent, TelemetryEventKind};

/// Declares a closed property vocabulary: the enum, its stable wire labels
/// and the full list of labels (used by the contract and its tests).
macro_rules! telemetry_labels {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $wire:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $( $(#[$vmeta])* $variant ),+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
            /// Every wire label, in declaration order.
            pub const VALUES: &'static [&'static str] = &[$($wire),+];

            /// The stable snake_case wire label.
            pub fn as_str(self) -> &'static str {
                match self {
                    $( $name::$variant => $wire ),+
                }
            }
        }
    };
}

telemetry_labels! {
    /// Isolation backend a sandbox runs on.
    SandboxBackendLabel {
        Docker => "docker",
        Firecracker => "firecracker",
        Microsandbox => "microsandbox",
        /// Rows from before the column existed, a dev-only backend, or a
        /// value this binary does not know.
        Other => "other",
    }
}

impl SandboxBackendLabel {
    /// Map a stored backend name; anything unrecognised is `other`.
    pub fn from_raw(raw: Option<&str>) -> Self {
        match raw {
            Some("docker") => Self::Docker,
            Some("firecracker") => Self::Firecracker,
            Some("microsandbox") => Self::Microsandbox,
            _ => Self::Other,
        }
    }
}

telemetry_labels! {
    /// Lifecycle class of a sandbox (ADR-036).
    SandboxLifecycleLabel {
        Ephemeral => "ephemeral",
        Workspace => "workspace",
    }
}

telemetry_labels! {
    /// Which path asked for the sandbox.
    SandboxOrigin {
        /// `POST /sandboxes` (SDK, CLI or console; all three call the API).
        Api => "api",
        /// The AI application workspace the platform keeps for an app.
        ApplicationWorkspace => "application_workspace",
        /// Another platform feature (AI chat and similar) on a user's behalf.
        Internal => "internal",
    }
}

telemetry_labels! {
    /// What the sandbox's work directory was seeded from.
    SandboxSeed {
        Empty => "none",
        /// An explicit git source in the request.
        Git => "git",
        Tarball => "tarball",
        /// The repository of the project the sandbox is attached to.
        Project => "project",
        /// Restored from a sandbox snapshot (ADR-037).
        Snapshot => "snapshot",
    }
}

telemetry_labels! {
    /// Where a workload was placed.
    PlacementLabel {
        ControlPlane => "control_plane",
        WorkerNode => "worker_node",
    }
}

impl PlacementLabel {
    /// From a nullable worker-node foreign key.
    pub fn from_node_id(node_id: Option<i32>) -> Self {
        match node_id {
            None => Self::ControlPlane,
            Some(_) => Self::WorkerNode,
        }
    }
}

telemetry_labels! {
    /// Outbound policy a sandbox enforces.
    SandboxEgressLabel {
        Internet => "internet",
        Restricted => "restricted",
    }
}

telemetry_labels! {
    /// Why a sandbox was destroyed.
    SandboxDestroyReason {
        /// Someone asked for it (console, API, CLI).
        User => "user",
        /// The stopped-sandbox retention removed it.
        Retention => "retention",
        /// Its worker node was evicted.
        NodeEviction => "node_eviction",
        /// A removal an earlier destroy left pending (its node did not
        /// answer in time), finished by a later pass.
        PendingRemoval => "pending_removal",
    }
}

telemetry_labels! {
    /// DNS provider type. Mirrors the provider types the binary supports;
    /// the local test double and unknown values are `other`.
    DnsProviderKind {
        Cloudflare => "cloudflare",
        Bunny => "bunny",
        Namecheap => "namecheap",
        Route53 => "route53",
        DigitalOcean => "digitalocean",
        Gcp => "gcp",
        Azure => "azure",
        PowerDns => "powerdns",
        Manual => "manual",
        Other => "other",
    }
}

impl DnsProviderKind {
    /// Map a stored provider type name; anything unrecognised is `other`.
    pub fn from_raw(raw: &str) -> Self {
        match raw {
            "cloudflare" => Self::Cloudflare,
            "bunny" => Self::Bunny,
            "namecheap" => Self::Namecheap,
            "route53" => Self::Route53,
            "digitalocean" => Self::DigitalOcean,
            "gcp" => Self::Gcp,
            "azure" => Self::Azure,
            "powerdns" => Self::PowerDns,
            "manual" => Self::Manual,
            _ => Self::Other,
        }
    }
}

telemetry_labels! {
    /// Which records a DNS provider may write.
    DnsRecordScopeLabel {
        WholeZone => "whole_zone",
        /// Limited to listed names (a subdomain delegated to Temps).
        Scoped => "scoped",
    }
}

telemetry_labels! {
    /// Generated hostname layout of a managed DNS zone.
    HostnameModeLabel {
        Standard => "standard",
        Flat => "flat",
    }
}

impl HostnameModeLabel {
    /// Map a stored mode; anything but `flat` is `standard`, the default.
    pub fn from_raw(raw: &str) -> Self {
        match raw {
            "flat" => Self::Flat,
            _ => Self::Standard,
        }
    }
}

telemetry_labels! {
    /// What started a deployment.
    DeployTrigger {
        GitPush => "git_push",
        Rollback => "rollback",
        /// An existing deployment promoted to another environment.
        Promotion => "promotion",
        /// A redeploy, an upload or an API call: everything else.
        Other => "other",
    }
}

/// Wire labels of [`count_bucket`].
pub const COUNT_BUCKETS: &[&str] = &["0", "1", "2-5", "6-20", "21-100", ">100"];

/// Coarse band for an inventory count. Exact counts of what an install runs
/// would help tell installs apart; the band answers "is this used at all,
/// lightly or heavily" without that.
pub fn count_bucket(count: u64) -> &'static str {
    match count {
        0 => "0",
        1 => "1",
        2..=5 => "2-5",
        6..=20 => "6-20",
        21..=100 => "21-100",
        _ => ">100",
    }
}

/// Wire labels of [`timeout_bucket`].
pub const TIMEOUT_BUCKETS: &[&str] = &["<=5m", "5-30m", "30m-2h", "2-8h", ">8h"];

/// Coarse band for a configured idle timeout or TTL.
pub fn timeout_bucket(seconds: u64) -> &'static str {
    match seconds {
        0..=300 => "<=5m",
        301..=1800 => "5-30m",
        1801..=7200 => "30m-2h",
        7201..=28_800 => "2-8h",
        _ => ">8h",
    }
}

/// Wire labels of [`age_bucket`].
pub const AGE_BUCKETS: &[&str] = &["<1h", "1-24h", "1-7d", ">7d"];

/// Coarse band for how long something lived before it was removed.
pub fn age_bucket(age: Duration) -> &'static str {
    const HOUR: u64 = 3600;
    match age.as_secs() {
        s if s < HOUR => "<1h",
        s if s < 24 * HOUR => "1-24h",
        s if s < 7 * 24 * HOUR => "1-7d",
        _ => ">7d",
    }
}

/// `sandbox_created`: a sandbox create finished and its compute is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCreated {
    pub backend: SandboxBackendLabel,
    pub lifecycle: SandboxLifecycleLabel,
    pub origin: SandboxOrigin,
    pub seed: SandboxSeed,
    pub attached_to_project: bool,
    pub placement: PlacementLabel,
    pub egress: SandboxEgressLabel,
    /// Configured idle timeout, sent as [`timeout_bucket`].
    pub timeout_secs: u64,
}

impl From<SandboxCreated> for TelemetryEvent {
    fn from(e: SandboxCreated) -> Self {
        TelemetryEvent::new(TelemetryEventKind::SandboxCreated)
            .with("backend", e.backend.as_str())
            .with("lifecycle", e.lifecycle.as_str())
            .with("origin", e.origin.as_str())
            .with("seed", e.seed.as_str())
            .with("attached_to_project", e.attached_to_project)
            .with("placement", e.placement.as_str())
            .with("egress", e.egress.as_str())
            .with("timeout_bucket", timeout_bucket(e.timeout_secs))
    }
}

/// `sandbox_create_failed`: a sandbox create was refused or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxCreateFailed {
    pub lifecycle: SandboxLifecycleLabel,
    pub origin: SandboxOrigin,
    pub seed: SandboxSeed,
    pub failure: OperationFailureCode,
}

impl From<SandboxCreateFailed> for TelemetryEvent {
    fn from(e: SandboxCreateFailed) -> Self {
        TelemetryEvent::new(TelemetryEventKind::SandboxCreateFailed)
            .with("lifecycle", e.lifecycle.as_str())
            .with("origin", e.origin.as_str())
            .with("seed", e.seed.as_str())
            .with_failure(e.failure)
    }
}

/// `sandbox_destroyed`: a sandbox was removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SandboxDestroyed {
    pub lifecycle: SandboxLifecycleLabel,
    pub reason: SandboxDestroyReason,
    pub placement: PlacementLabel,
    /// Time since the sandbox was created, sent as [`age_bucket`].
    pub age: Duration,
}

impl From<SandboxDestroyed> for TelemetryEvent {
    fn from(e: SandboxDestroyed) -> Self {
        TelemetryEvent::new(TelemetryEventKind::SandboxDestroyed)
            .with("lifecycle", e.lifecycle.as_str())
            .with("reason", e.reason.as_str())
            .with("placement", e.placement.as_str())
            .with("age_bucket", age_bucket(e.age))
    }
}

/// `dns_provider_added`: a DNS provider's credentials passed the connection
/// test and it was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsProviderAdded {
    pub provider: DnsProviderKind,
    pub record_scope: DnsRecordScopeLabel,
}

impl From<DnsProviderAdded> for TelemetryEvent {
    fn from(e: DnsProviderAdded) -> Self {
        TelemetryEvent::new(TelemetryEventKind::DnsProviderAdded)
            .with("provider", e.provider.as_str())
            .with("record_scope", e.record_scope.as_str())
    }
}

/// `dns_provider_validation_failed`: the connection test of new or changed
/// DNS provider credentials failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsProviderValidationFailed {
    pub provider: DnsProviderKind,
    pub failure: OperationFailureCode,
}

impl From<DnsProviderValidationFailed> for TelemetryEvent {
    fn from(e: DnsProviderValidationFailed) -> Self {
        TelemetryEvent::new(TelemetryEventKind::DnsProviderValidationFailed)
            .with("provider", e.provider.as_str())
            .with_failure(e.failure)
    }
}

/// `dns_managed_domain_added`: a zone was put under a DNS provider's
/// management.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DnsManagedDomainAdded {
    pub provider: DnsProviderKind,
    pub auto_manage: bool,
    pub proxied_by_default: bool,
    pub sync_generated_records: bool,
    pub hostname_mode: HostnameModeLabel,
}

impl From<DnsManagedDomainAdded> for TelemetryEvent {
    fn from(e: DnsManagedDomainAdded) -> Self {
        TelemetryEvent::new(TelemetryEventKind::DnsManagedDomainAdded)
            .with("provider", e.provider.as_str())
            .with("auto_manage", e.auto_manage)
            .with("proxied_by_default", e.proxied_by_default)
            .with("sync_generated_records", e.sync_generated_records)
            .with("hostname_mode", e.hostname_mode.as_str())
    }
}

/// Bucketed counts of what an install has configured, attached to
/// `instance_started` and the daily `instance_heartbeat`. One snapshot a day
/// answers "which features does this install use" for every feature at once,
/// at a fixed cost that does not grow with traffic.
///
/// A `None` field is a count that could not be read (the table is missing on
/// this build, or the query failed) and is left out rather than sent as zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FeatureInventory {
    /// Sandboxes not destroyed (running or stopped).
    pub sandboxes: Option<u64>,
    pub dns_providers: Option<u64>,
    pub dns_managed_domains: Option<u64>,
    pub custom_domains: Option<u64>,
    pub tls_certificates: Option<u64>,
    pub backup_schedules: Option<u64>,
    pub monitors: Option<u64>,
    pub feature_flags: Option<u64>,
    pub email_providers: Option<u64>,
    pub status_pages: Option<u64>,
    pub ai_gateway_providers: Option<u64>,
    pub oidc_providers: Option<u64>,
    pub git_providers: Option<u64>,
}

/// Inventory property keys, in the order [`FeatureInventory::fields`] yields
/// them. Each is sent as a [`count_bucket`] label.
pub const FEATURE_INVENTORY_KEYS: &[&str] = &[
    "sandboxes_bucket",
    "dns_providers_bucket",
    "dns_managed_domains_bucket",
    "custom_domains_bucket",
    "tls_certificates_bucket",
    "backup_schedules_bucket",
    "monitors_bucket",
    "feature_flags_bucket",
    "email_providers_bucket",
    "status_pages_bucket",
    "ai_gateway_providers_bucket",
    "oidc_providers_bucket",
    "git_providers_bucket",
];

impl FeatureInventory {
    fn fields(&self) -> [Option<u64>; 13] {
        [
            self.sandboxes,
            self.dns_providers,
            self.dns_managed_domains,
            self.custom_domains,
            self.tls_certificates,
            self.backup_schedules,
            self.monitors,
            self.feature_flags,
            self.email_providers,
            self.status_pages,
            self.ai_gateway_providers,
            self.oidc_providers,
            self.git_providers,
        ]
    }

    /// Attach every readable count to `event` as a bucket label.
    pub fn apply(&self, event: TelemetryEvent) -> TelemetryEvent {
        FEATURE_INVENTORY_KEYS
            .iter()
            .zip(self.fields())
            .fold(event, |event, (key, count)| {
                event.with_opt(*key, count.map(count_bucket))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(event: &TelemetryEvent) -> Vec<&str> {
        event.properties.keys().map(String::as_str).collect()
    }

    #[test]
    fn label_vocabularies_are_snake_case_unique_and_complete() {
        fn check(values: &[&str], variants: usize) {
            assert_eq!(values.len(), variants);
            let mut seen = std::collections::HashSet::new();
            for value in values {
                assert!(
                    value
                        .chars()
                        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "label '{value}' must be snake_case"
                );
                assert!(seen.insert(value), "duplicate label '{value}'");
            }
        }
        check(SandboxBackendLabel::VALUES, SandboxBackendLabel::ALL.len());
        check(
            SandboxLifecycleLabel::VALUES,
            SandboxLifecycleLabel::ALL.len(),
        );
        check(SandboxOrigin::VALUES, SandboxOrigin::ALL.len());
        check(SandboxSeed::VALUES, SandboxSeed::ALL.len());
        check(PlacementLabel::VALUES, PlacementLabel::ALL.len());
        check(SandboxEgressLabel::VALUES, SandboxEgressLabel::ALL.len());
        check(
            SandboxDestroyReason::VALUES,
            SandboxDestroyReason::ALL.len(),
        );
        check(DnsProviderKind::VALUES, DnsProviderKind::ALL.len());
        check(DnsRecordScopeLabel::VALUES, DnsRecordScopeLabel::ALL.len());
        check(HostnameModeLabel::VALUES, HostnameModeLabel::ALL.len());
        check(DeployTrigger::VALUES, DeployTrigger::ALL.len());
    }

    #[test]
    fn unknown_raw_values_map_to_other() {
        assert_eq!(
            SandboxBackendLabel::from_raw(Some("local")),
            SandboxBackendLabel::Other
        );
        assert_eq!(
            SandboxBackendLabel::from_raw(None),
            SandboxBackendLabel::Other
        );
        assert_eq!(
            SandboxBackendLabel::from_raw(Some("firecracker")),
            SandboxBackendLabel::Firecracker
        );
        // The local ACME test double never reaches dashboards as its own value.
        assert_eq!(DnsProviderKind::from_raw("pebble"), DnsProviderKind::Other);
        assert_eq!(
            DnsProviderKind::from_raw("route53"),
            DnsProviderKind::Route53
        );
        assert_eq!(HostnameModeLabel::from_raw("flat"), HostnameModeLabel::Flat);
        assert_eq!(
            HostnameModeLabel::from_raw("anything"),
            HostnameModeLabel::Standard
        );
    }

    #[test]
    fn every_dns_provider_kind_round_trips() {
        for kind in DnsProviderKind::ALL {
            assert_eq!(DnsProviderKind::from_raw(kind.as_str()), *kind);
        }
    }

    #[test]
    fn buckets_cover_their_boundaries() {
        let counts = [
            (0, "0"),
            (1, "1"),
            (2, "2-5"),
            (5, "2-5"),
            (6, "6-20"),
            (20, "6-20"),
            (21, "21-100"),
            (100, "21-100"),
            (101, ">100"),
        ];
        for (count, label) in counts {
            assert_eq!(count_bucket(count), label, "{count}");
            assert!(COUNT_BUCKETS.contains(&label));
        }
        let timeouts = [
            (60, "<=5m"),
            (300, "<=5m"),
            (301, "5-30m"),
            (1800, "5-30m"),
            (3600, "30m-2h"),
            (7201, "2-8h"),
            (86_400, ">8h"),
        ];
        for (seconds, label) in timeouts {
            assert_eq!(timeout_bucket(seconds), label, "{seconds}");
            assert!(TIMEOUT_BUCKETS.contains(&label));
        }
        let ages = [
            (0, "<1h"),
            (3599, "<1h"),
            (3600, "1-24h"),
            (86_400, "1-7d"),
            (7 * 86_400, ">7d"),
        ];
        for (seconds, label) in ages {
            assert_eq!(age_bucket(Duration::from_secs(seconds)), label, "{seconds}");
            assert!(AGE_BUCKETS.contains(&label));
        }
    }

    #[test]
    fn sandbox_created_carries_exactly_its_closed_properties() {
        let event: TelemetryEvent = SandboxCreated {
            backend: SandboxBackendLabel::Docker,
            lifecycle: SandboxLifecycleLabel::Workspace,
            origin: SandboxOrigin::Api,
            seed: SandboxSeed::Project,
            attached_to_project: true,
            placement: PlacementLabel::WorkerNode,
            egress: SandboxEgressLabel::Restricted,
            timeout_secs: 3600,
        }
        .into();
        assert_eq!(event.event_type, "sandbox_created");
        assert_eq!(
            keys(&event),
            [
                "attached_to_project",
                "backend",
                "egress",
                "lifecycle",
                "origin",
                "placement",
                "seed",
                "timeout_bucket"
            ]
        );
        assert_eq!(event.properties["backend"], "docker");
        assert_eq!(event.properties["lifecycle"], "workspace");
        assert_eq!(event.properties["seed"], "project");
        assert_eq!(event.properties["placement"], "worker_node");
        assert_eq!(event.properties["timeout_bucket"], "30m-2h");
        assert_eq!(event.properties["attached_to_project"], true);
    }

    #[test]
    fn failure_and_destroy_events_never_carry_raw_values() {
        let failed: TelemetryEvent = SandboxCreateFailed {
            lifecycle: SandboxLifecycleLabel::Ephemeral,
            origin: SandboxOrigin::Internal,
            seed: SandboxSeed::Git,
            failure: OperationFailureCode::classify(
                "clone of https://git.example.test/team/app failed: authentication failed",
            ),
        }
        .into();
        assert_eq!(failed.properties["failure_code"], "authentication");
        let serialized = serde_json::to_string(&failed).unwrap();
        assert!(!serialized.contains("example.test"));
        assert!(!serialized.contains("team/app"));

        let destroyed: TelemetryEvent = SandboxDestroyed {
            lifecycle: SandboxLifecycleLabel::Ephemeral,
            reason: SandboxDestroyReason::Retention,
            placement: PlacementLabel::ControlPlane,
            age: Duration::from_secs(2 * 86_400),
        }
        .into();
        assert_eq!(
            keys(&destroyed),
            ["age_bucket", "lifecycle", "placement", "reason"]
        );
        assert_eq!(destroyed.properties["age_bucket"], "1-7d");
        assert_eq!(destroyed.properties["reason"], "retention");
    }

    #[test]
    fn dns_events_carry_provider_kind_and_flags_only() {
        let added: TelemetryEvent = DnsProviderAdded {
            provider: DnsProviderKind::Cloudflare,
            record_scope: DnsRecordScopeLabel::Scoped,
        }
        .into();
        assert_eq!(keys(&added), ["provider", "record_scope"]);
        assert_eq!(added.properties["record_scope"], "scoped");

        let failed: TelemetryEvent = DnsProviderValidationFailed {
            provider: DnsProviderKind::Route53,
            failure: OperationFailureCode::Authentication,
        }
        .into();
        assert_eq!(
            keys(&failed),
            ["classifier_version", "failure_code", "provider"]
        );

        let zone: TelemetryEvent = DnsManagedDomainAdded {
            provider: DnsProviderKind::Manual,
            auto_manage: true,
            proxied_by_default: false,
            sync_generated_records: true,
            hostname_mode: HostnameModeLabel::Flat,
        }
        .into();
        assert_eq!(
            keys(&zone),
            [
                "auto_manage",
                "hostname_mode",
                "provider",
                "proxied_by_default",
                "sync_generated_records"
            ]
        );
    }

    #[test]
    fn inventory_sends_buckets_and_omits_unreadable_counts() {
        let inventory = FeatureInventory {
            sandboxes: Some(3),
            dns_providers: Some(0),
            monitors: Some(250),
            ..FeatureInventory::default()
        };
        let event = inventory.apply(TelemetryEvent::new(TelemetryEventKind::InstanceHeartbeat));
        assert_eq!(event.properties["sandboxes_bucket"], "2-5");
        assert_eq!(event.properties["dns_providers_bucket"], "0");
        assert_eq!(event.properties["monitors_bucket"], ">100");
        assert!(!event.properties.contains_key("feature_flags_bucket"));
        assert_eq!(event.properties.len(), 3);
        assert_eq!(FEATURE_INVENTORY_KEYS.len(), inventory.fields().len());
    }
}
