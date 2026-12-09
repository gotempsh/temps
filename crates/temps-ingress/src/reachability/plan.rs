// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What *Make it reachable* would do for an address, from what the cluster
//! already has (ADR 064 D4). Pure: the service gathers the facts.
//!
//! For the public audience, in the order Temps prefers them:
//!
//! | What the cluster has | Option | Actions |
//! |---|---|---|
//! | A tunnel that would publish the hostname | `existing_tunnel` | 1 |
//! | A tunnel that covers it but would not publish it | `existing_tunnel` (confirmed when it changes a choice) | 2 |
//! | A direct ingress on port 80 and a zone Temps manages | `direct_managed_dns` | 1 |
//! | A Cloudflare account, no covering tunnel | `new_tunnel` | 2 |
//! | Nothing | `new_tunnel_with_token` | 3 |
//! | A direct ingress on port 80, DNS elsewhere | `direct_manual_dns` | 2 |
//!
//! Direct options issue the certificate with HTTP-01, so they are only
//! offered when a direct ingress answers on port 80.
//!
//! For the private audience (ADR 064 D5) there is one option,
//! `private_worker`: a worker whose owner put it in `private` mode serves
//! the address on its private listener, DNS in a zone Temps manages points
//! at that listener, and the certificate comes over DNS-01. Temps cannot
//! turn private mode on itself; without such a worker the plan names the
//! command and the worker to run it on.
//!
//! A worker whose owner also allowed Tailscale Serve (ADR 065 D1) offers
//! `tailscale_serve` instead: the worker's own tailnet name, served by
//! tailscaled, with no DNS record and no ACME. It and the listener are
//! exclusive on one worker, refused both ways.
//!
//! Any other name under the worker's tailnet is a Tailscale Service
//! (`tailscale_service`): the app's own name, which needs the cluster's
//! Tailscale OAuth client (`tailscale_service_with_credential` pastes one)
//! and a tagged worker. With nothing asked for, the plan suggests, in
//! ADR 065 D1's order: a Service when a usable credential exists, the
//! machine's name, an address under a zone for the listener, then a Service
//! after pasting a credential.
//!
//! "Would publish" is ADR 058 D9's effective publication state
//! ([`PublicationIntent`]), not whether a tunnel's domain covers the
//! hostname: a hostname choice wins over automatic selection, and a tunnel
//! with `auto_publish` off publishes only the hostnames chosen for it. An
//! option that changes a hostname's choice says so in `confirmation`.
//!
//! [`fingerprint`] hashes everything a plan depends on, so `apply` can tell
//! a plan the cluster has moved on from: that includes the current content
//! of every DNS record the plan would write (provider, record id, type,
//! content, modification time), read when planning ([`records_to_read`]).

use std::collections::{HashMap, HashSet};

use sha2::{Digest, Sha256};
use temps_core::tailnet::{messages as tailnet_messages, TailscaleReport};
use temps_core::ways_in::{private_allow_list_message, PrivateAllowList};
use temps_core::worker_ingress::{address_scope, AddressScope};

use temps_auth::permissions::Permission;
use temps_core::gate::GateKind;

use super::access::{AccessApp, AccessPolicyAnswer};
use super::compute::{
    is_local_only, ControlPlaneHost, DirectIngress, INGRESS_SETUP_PATH, PRIVATE_COMMAND,
    TAILNET_REPORT_STALE_MINUTES,
};
use super::edge_rules::{below_free_certificate, EdgeRulePurpose, HttpPolicy};
use super::model::{
    ActionKind, AddressAudience, Audience, AudienceChoice, PlanBlocked, PlanOption, PlanOptionKind,
    PlanStep, PlannedRecord, ReachAction, ReachabilityPlan, ServiceDefinition, StepKind,
    WayInChoice,
};
use crate::registry::{FieldChoice, FieldKind, ProviderRegistry, SetupField};
use crate::service::{covers, normalize_host, record_label, PublicationIntent, TunnelFact};

/// Field keys of the apply request.
pub const FIELD_ADDRESS: &str = "address";
pub const FIELD_DNS_PROVIDER: &str = "dns_provider_id";
pub const FIELD_TOKEN: &str = "cloudflare_api_token";
/// What a tunnel address answers besides HTTPS (ADR 070): an
/// [`HttpPolicy`] value.
pub const FIELD_HTTP_POLICY: &str = "http_policy";
/// Whether the record Temps writes for a direct address is proxied by the
/// zone's provider (Cloudflare's orange cloud): `proxied` or `dns_only`.
pub const FIELD_DNS_PROXY: &str = "dns_proxy";
const DNS_PROXIED: &str = "proxied";
const DNS_ONLY: &str = "dns_only";
/// The teams that may sign in to a signed-in address (ADR 065 D7).
pub const FIELD_GATE_TEAMS: &str = "gate_teams";
/// The users that may sign in to a signed-in address (ADR 065 D7).
pub const FIELD_GATE_USERS: &str = "gate_users";
/// The Cloudflare Access token whose account gets the app (ADR 065 D9).
pub const FIELD_ACCESS_PROVIDER: &str = "access_provider_id";
/// Who a new Access app lets in: email addresses, and email domains.
pub const FIELD_ACCESS_EMAILS: &str = "access_emails";
pub const FIELD_ACCESS_EMAIL_DOMAINS: &str = "access_email_domains";
/// Where a Cloudflare Access token is added.
pub const ACCESS_SETUP_PATH: &str = "/dns-providers#cloudflare-access";
/// Where the control plane's public address is set.
pub const EDGE_TARGET_SETTINGS_PATH: &str = "/settings#edge-target";
/// Where DNS providers and their zones are managed.
pub const DNS_PROVIDERS_PATH: &str = "/dns-providers";

/// A saved Cloudflare Access token, and the apps in its account that
/// protect the planned address (ADR 065 D9).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessProviderFact {
    pub id: i32,
    pub name: String,
    /// Its apps covering the address, ranked by [`super::access::covering`]
    /// (the one Cloudflare enforces first); why they could not be read.
    pub covering: Result<Vec<AccessApp>, String>,
}

/// What a Cloudflare Access plan does about the app in front of an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessChoice<'a> {
    /// No Access token is saved.
    NoProvider,
    /// An account's apps could not be read, so Temps cannot tell whether
    /// one already covers the address.
    Unreadable {
        provider: &'a AccessProviderFact,
        error: &'a str,
    },
    /// An existing app covers it: used as found, never edited or deleted.
    Existing {
        provider: &'a AccessProviderFact,
        app: &'a AccessApp,
    },
    /// None does: the run creates one in one of these accounts.
    Create(Vec<&'a AccessProviderFact>),
}

/// The app a Cloudflare Access plan for an address uses or creates.
pub fn access_choice(facts: &PlanFacts) -> AccessChoice<'_> {
    if facts.access_providers.is_empty() {
        return AccessChoice::NoProvider;
    }
    for provider in &facts.access_providers {
        match &provider.covering {
            Err(error) => return AccessChoice::Unreadable { provider, error },
            Ok(apps) => {
                // `covering` comes ranked: the app Cloudflare enforces first.
                if let Some(app) = apps.first() {
                    return AccessChoice::Existing { provider, app };
                }
            }
        }
    }
    AccessChoice::Create(facts.access_providers.iter().collect())
}

/// A zone a DNS provider of the cluster manages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZoneFact {
    pub provider_id: i32,
    pub provider_name: String,
    pub provider_type: String,
    pub domain: String,
    pub verified: bool,
    pub auto_manage: bool,
    /// Records Temps writes in the zone are proxied by the provider
    /// (Cloudflare's orange cloud) unless a write says otherwise (ADR 031).
    pub proxied_by_default: bool,
    /// The names the zone's provider may touch, when the operator limited
    /// it to part of the zone (a delegated subdomain such as
    /// `apps.example.com` in `example.com`); `None`: the whole zone.
    pub record_scope: Option<temps_dns::RecordScope>,
}

impl ZoneFact {
    /// Whether the zone's provider can proxy a record (Cloudflare).
    pub fn can_proxy(&self) -> bool {
        self.provider_type == "cloudflare"
    }

    fn name(&self) -> String {
        self.domain.trim_end_matches('.').to_ascii_lowercase()
    }

    /// Whether `address` is the zone or under it, by whole labels.
    fn contains(&self, address: &str) -> bool {
        let zone = self.name();
        address == zone || address.ends_with(&format!(".{zone}"))
    }

    /// Whether Temps may write `address`'s records in this zone: it is in
    /// the zone and in the provider's record scope, if it has one.
    pub fn admits(&self, address: &str) -> bool {
        self.contains(address)
            && self
                .record_scope
                .as_ref()
                .is_none_or(|scope| scope.covers(address))
    }

    /// The domains addresses are suggested under: the zone, or the scope's
    /// entries inside it when the provider is limited to part of the zone.
    /// A scope at or above the zone's apex admits the whole zone.
    pub fn suggestion_domains(&self) -> Vec<String> {
        match &self.record_scope {
            None => vec![self.name()],
            Some(scope) if scope.covers(&self.name()) => vec![self.name()],
            Some(scope) => scope
                .entries()
                .iter()
                .filter(|entry| self.contains(entry))
                .cloned()
                .collect(),
        }
    }
}

/// A worker in `private` mode (ADR 064 D5), as it reports itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PrivateWorkerFact {
    pub id: i32,
    pub name: String,
    /// The private listener's address, when it is bound on a private one.
    pub listener: Option<std::net::IpAddr>,
    /// That address is the worker's Tailscale one.
    pub tailscale: bool,
    /// Why the listener is not running, as the worker reported it.
    pub error: Option<String>,
    /// The ranges the listener admits (ADR-115 D8), `10.8.0.0/24`; `None`
    /// from agents that predate it.
    pub admit: Option<String>,
}

/// A worker's tailscaled as its agent last reported it (ADR 065 D2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailnetWorkerFact {
    pub id: i32,
    pub name: String,
    pub report: TailscaleReport,
    /// How old the report is.
    pub minutes_ago: i64,
    /// Its phase 2 private listener, when that is bound on its Tailscale
    /// address: Serve on 443 there would take its traffic.
    pub listener_on_tailscale: Option<std::net::IpAddr>,
}

/// A Serve entry the control plane declared for a worker (ADR 065 D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeEntryFact {
    pub node_id: i32,
    pub hostname: String,
    /// `tailscale_serve` or `tailscale_service`.
    pub via: String,
    pub service: Option<String>,
    pub removing: bool,
}

/// The cluster's Tailscale OAuth client (ADR 065 D2), as planning found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TailscaleCredentialFact {
    pub id: i32,
    pub name: String,
    /// Why a run cannot use it (a scope missing or unproven), when it
    /// cannot: the Service way in is then unavailable.
    pub refusal: Option<String>,
}

/// What the Tailscale API holds at the Service name a plan is for, read
/// when planning (ADR 065 D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceSeen {
    Absent,
    Found(ServiceDefinition),
    /// The read failed: nothing is offered on a guess.
    Unreadable(String),
}

impl PrivateWorkerFact {
    pub fn ready(&self) -> Option<std::net::IpAddr> {
        self.listener.filter(|_| self.error.is_none())
    }

    /// The range an address served by this listener at `ip` admits: what
    /// the listener reports, or for an agent that predates it, the
    /// listener's private block.
    pub fn range(&self, ip: std::net::IpAddr) -> Option<String> {
        self.admit
            .clone()
            .or_else(|| temps_core::worker_ingress::private_block(ip).map(str::to_string))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NamedId {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, Default)]
pub struct PlanFacts {
    pub audience: Audience,
    pub project_slug: String,
    pub environment_slug: String,
    pub environment_name: String,
    pub deployed: bool,
    /// The address asked for, as given.
    pub requested: Option<String>,
    /// Addresses already on this environment.
    pub attached_here: Vec<String>,
    /// Custom domains of every other environment.
    pub taken_elsewhere: HashSet<String>,
    /// The console's host and the public ingress host: never an app's
    /// address (ADR-115 D5), whatever its audience.
    pub platform_hosts: Vec<String>,
    pub tunnels: Vec<TunnelFact>,
    pub zones: Vec<ZoneFact>,
    /// Active Cloudflare DNS providers.
    pub cloudflare_accounts: Vec<NamedId>,
    pub directs: Vec<DirectIngress>,
    /// When the environment runs on the control plane alone and the control
    /// plane is no direct ingress: the hosts it is reached at and what they
    /// resolve to, none of it public. Empty when it has no such host.
    pub control_plane_hosts: Option<Vec<ControlPlaneHost>>,
    /// Why the address the server knows for itself cannot be an origin
    /// (a known proxy's edge, or a non-public edge target), when that is
    /// why the control plane is no direct ingress.
    pub control_plane_refusal: Option<String>,
    /// Active workers that let Temps run a tunnel on them.
    pub tunnel_workers: Vec<NamedId>,
    /// Whether the control plane can run a tunnel itself (ADR-107 D2): it
    /// runs connectors in this process and its proxy took the tunnel origin.
    pub control_plane_tunnels: bool,
    /// Why it cannot, when [`Self::control_plane_tunnels`] is false.
    pub control_plane_tunnel_refusal: Option<String>,
    /// Active workers whose owner keeps Temps from exposing them.
    pub workers_refusing: Vec<String>,
    /// Whether workers serve the environment, so a tunnel can carry it.
    pub served_by_workers: bool,
    /// Every container of the current deployment runs on a worker, whether
    /// or not any of its hostnames is public there.
    pub on_workers: bool,
    /// At least one container of the current deployment runs on a worker.
    pub some_on_workers: bool,
    /// Which tunnel would publish each hostname asked about (ADR 058 D9).
    pub intents: HashMap<String, PublicationIntent>,
    /// An IP allow list of only private ranges governing the environment,
    /// which no visitor through a tunnel can match (ADR 064 D9).
    pub private_rule: Option<PrivateAllowList>,
    /// The environment's addresses and their audiences.
    pub audiences: Vec<(String, Audience)>,
    /// Public hostnames that reach one Compose service of the environment
    /// (generated `<service>--<env>` names, service custom domains). They
    /// open the same app, and a signed-in plan says so (ADR 065 D8).
    pub service_addresses: Vec<String>,
    /// Every hostname choice.
    pub choices: Vec<(String, Option<i32>)>,
    /// Active workers and their ingress mode.
    pub worker_modes: Vec<(i32, Option<String>)>,
    /// What is at each `(hostname, record type)` the plan would write, as
    /// read when planning ([`records_to_read`]).
    pub dns_records: Vec<(String, String, PlannedRecord)>,
    /// Workers in `private` mode.
    pub private_workers: Vec<PrivateWorkerFact>,
    /// The worker to name when none is in private mode: one the
    /// environment runs on, else the first active worker.
    pub suggested_private_worker: Option<String>,
    /// The environment's private addresses and the range each is bound to.
    pub private_ranges: Vec<(String, Option<String>)>,
    /// The label a tunnel's environment hosts give this environment
    /// (ADR 068 D3): its subdomain, or the production template's.
    pub environment_host_label: Option<String>,
    /// Whether the environment or its project has password protection on,
    /// which applies on top of a sign-in (ADR 065 D7).
    pub password_protected: bool,
    /// For `signed_in`: the gate asked for.
    pub gate: GateKind,
    /// For Cloudflare Access: the saved tokens and the apps covering the
    /// planned address. Read only for such a plan.
    pub access_providers: Vec<AccessProviderFact>,
    /// Workers that report their tailscaled (ADR 065 D2).
    pub tailnet_workers: Vec<TailnetWorkerFact>,
    /// The Serve entries declared on those workers.
    pub serve_entries: Vec<ServeEntryFact>,
    /// The cluster's Tailscale OAuth client, when it has one (ADR 065 D2).
    pub tailscale_credential: Option<TailscaleCredentialFact>,
    /// The Service name the plan is for (`svc:myapp`) and what the API
    /// holds there, read once the address is known.
    pub service_seen: Option<(String, ServiceSeen)>,
    /// ADR 031's install id: a Service whose marker carries it is Temps'.
    pub install_id: String,
    /// For `tailnet_users`: who the address is to admit, normalized (ADR
    /// 065 D6).
    pub principals: Vec<temps_core::tailnet::TailnetPrincipal>,
    /// Who the requested address admits now, when it is `tailnet_users`.
    pub principals_now: Vec<temps_core::tailnet::TailnetPrincipal>,
    /// Workers whose agent reports `tailnet_identity.v1`: the only ones a
    /// `tailnet_users` address is sent to.
    pub identity_workers: Vec<String>,
    /// The recorded HTTPS-only choice of each attached address that has
    /// one (ADR 070).
    pub http_policies: HashMap<String, HttpPolicy>,
}

/// The worker a private plan serves through: the first whose private
/// listener is bound on a private address.
pub fn private_worker(facts: &PlanFacts) -> Option<(&PrivateWorkerFact, std::net::IpAddr)> {
    facts
        .private_workers
        .iter()
        .find_map(|w| w.ready().map(|ip| (w, ip)))
}

/// The `A`/`AAAA` record type for an address.
pub fn record_type_of(ip: std::net::IpAddr) -> &'static str {
    match ip {
        std::net::IpAddr::V4(_) => "A",
        std::net::IpAddr::V6(_) => "AAAA",
    }
}

/// The records a plan for `address` could write through a zone Temps
/// manages: the service reads them before planning, so the plan shows
/// what would change and its fingerprint holds them.
pub fn records_to_read(facts: &PlanFacts, address: &str) -> Vec<(String, String)> {
    if !zone_for(address, &facts.zones).is_some_and(|z| z.verified) {
        return Vec::new();
    }
    let mut out: Vec<(String, String)> = Vec::new();
    if facts.audience.is_private() {
        if let Some((_, ip)) = private_worker(facts) {
            out.push((address.to_string(), record_type_of(ip).to_string()));
        }
    } else {
        // Both direct options write a record: the managed one through the
        // DNS-01 ingress (port 80 not needed), the manual one through the
        // HTTP-01 ingress. Each may be a different ingress or address type,
        // so read the record either would write.
        for direct in [dns01_direct(facts), http01_direct(facts)]
            .into_iter()
            .flatten()
        {
            out.push((
                address.to_string(),
                record_type_of(direct.ips[0]).to_string(),
            ));
        }
    }
    out.sort();
    out.dedup();
    out
}

/// What the plan saw at `host`'s `record_type` record.
pub fn planned_record(facts: &PlanFacts, host: &str, record_type: &str) -> PlannedRecord {
    facts
        .dns_records
        .iter()
        .find(|(h, t, _)| h == host && t == record_type)
        .map(|(_, _, r)| r.clone())
        .unwrap_or_default()
}

/// The address a plan is for: as asked, else a suggestion. `Err` with why
/// the address asked for cannot be used.
pub fn planned_address(facts: &PlanFacts) -> Result<Option<String>, String> {
    match facts.requested.as_deref().map(str::trim) {
        Some(requested) if !requested.is_empty() => match normalize_host(requested) {
            Err(error) => Err(error.to_string()),
            Ok(host) if is_local_only(&host) => Err(format!(
                "{host} only resolves to the computer it is opened on. Use a hostname on a \
                 domain you own."
            )),
            Ok(host) if facts.platform_hosts.contains(&host) => Err(format!(
                "{host} is this Temps console's own address, and an app is never served there. \
                 Use another hostname."
            )),
            Ok(host) if facts.taken_elsewhere.contains(&host) => Err(format!(
                "{host} is already attached to another environment. Remove it there first, or \
                 use another hostname."
            )),
            Ok(host) => Ok(Some(host)),
        },
        _ => Ok(suggest_address(facts)),
    }
}

/// The `(id, aud)` of the Access apps an account has for the address, in
/// the fingerprint; `None` stands for an account that could not be read.
type AppIds<'a> = Vec<(&'a str, &'a str)>;

/// The address the plan for `facts.audience` is for: what the stored plan
/// records and the fingerprint covers.
pub fn address_for_audience(
    facts: &PlanFacts,
    providers: &ProviderRegistry,
) -> Result<Option<String>, String> {
    match providers.planner(facts.audience) {
        Some(planner) => planner.address(facts),
        None => planned_address(facts),
    }
}

/// A hash of everything a plan for `address` depends on (ADR 064 D4).
pub fn fingerprint(facts: &PlanFacts, address: Option<&str>) -> String {
    let mut tunnels = facts.tunnels.clone();
    tunnels.sort_by_key(|t| t.id);
    let mut zones = facts.zones.clone();
    zones.sort_by(|a, b| (a.provider_id, &a.domain).cmp(&(b.provider_id, &b.domain)));
    let mut accounts: Vec<i32> = facts.cloudflare_accounts.iter().map(|a| a.id).collect();
    accounts.sort_unstable();
    let mut audiences = facts.audiences.clone();
    audiences.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));
    let mut choices = facts.choices.clone();
    choices.sort();
    let mut modes = facts.worker_modes.clone();
    modes.sort();
    let mut directs: Vec<_> = facts
        .directs
        .iter()
        .map(|d| {
            (
                &d.name,
                d.node_id,
                &d.ips,
                d.takes_port_80,
                d.check_failed.is_some(),
            )
        })
        .collect();
    directs.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));
    let intent = address.map(|a| intent_of(facts, a));
    let mut records = facts.dns_records.clone();
    records.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    // The admitted ranges too: they become the address's range on apply, so
    // a listener that broadens (or narrows) who it admits since planning
    // must not apply a range the operator never saw.
    let mut private_workers: Vec<_> = facts
        .private_workers
        .iter()
        .map(|w| (w.id, w.listener, w.tailscale, w.error.is_some(), &w.admit))
        .collect();
    private_workers.sort();
    let mut ranges = facts.private_ranges.clone();
    ranges.sort();
    // An app created or removed in Cloudflare since planning changes what
    // an Access plan does.
    let mut access: Vec<(i32, Option<AppIds<'_>>)> = facts
        .access_providers
        .iter()
        .map(|p| {
            let apps = p.covering.as_ref().ok().map(|apps| {
                let mut ids: Vec<(&str, &str)> = apps
                    .iter()
                    .map(|a| (a.id.as_str(), a.aud.as_str()))
                    .collect();
                ids.sort();
                ids
            });
            (p.id, apps)
        })
        .collect();
    access.sort_by_key(|(id, _)| *id);
    let gate = (facts.audience == Audience::SignedIn).then_some(facts.gate);
    // ADR 065 D4: the Tailscale facts as last reported, without the inside
    // checks and entry outcomes, which change on every pass.
    let mut tailnet: Vec<_> = facts
        .tailnet_workers
        .iter()
        .map(|w| {
            let r = &w.report;
            // Tuples over twelve fields have no `Debug`: two halves.
            (
                (
                    w.id,
                    r.consent,
                    r.root,
                    r.state,
                    r.version.clone(),
                    r.backend_state.clone(),
                    r.tags.clone(),
                ),
                (
                    r.magic_dns,
                    r.https(),
                    r.dns_name.clone(),
                    r.port_443_held_by.clone(),
                    r.port_443_funnel,
                    w.minutes_ago > TAILNET_REPORT_STALE_MINUTES,
                    w.listener_on_tailscale,
                ),
            )
        })
        .collect();
    tailnet.sort_by_key(|t| t.0 .0);
    let mut entries: Vec<_> = facts
        .serve_entries
        .iter()
        .map(|e| (e.node_id, &e.hostname, &e.via, &e.service, e.removing))
        .collect();
    entries.sort();
    // ADR 065 D4: the credential, and the Service as read when planning.
    let credential = facts
        .tailscale_credential
        .as_ref()
        .map(|c| (c.id, c.refusal.is_some()));
    let seen = &facts.service_seen;
    // ADR-107 D5: a control plane that can run the tunnel offers what one
    // that cannot does not. Only appended when it can, so other plans hash
    // as before.
    let served = if facts.control_plane_tunnels {
        format!("{}|cp", facts.served_by_workers)
    } else {
        facts.served_by_workers.to_string()
    };
    let canonical = format!(
        "v5|{:?}|{address:?}|{audiences:?}|{}|{}|{}|{tunnels:?}|{choices:?}|{zones:?}|\
         {accounts:?}|{directs:?}|{modes:?}|{intent:?}|{:?}|{records:?}|{private_workers:?}|\
         {ranges:?}|{tailnet:?}|{entries:?}|{credential:?}|{seen:?}|{:?}{}",
        facts.audience,
        facts.deployed,
        served,
        address.is_some_and(|a| facts.taken_elsewhere.contains(a)),
        facts.private_rule,
        facts.environment_host_label,
        // Only signed-in plans gain a part, so other plans hash as before.
        gate.map(|gate| format!("|{gate:?}|{access:?}"))
            .unwrap_or_default(),
    );
    // ADR 065 D6: who it admits, asked for and now, and which agents can
    // check it. Only for `tailnet_users`, so other plans hash as before.
    let canonical = if facts.audience == Audience::TailnetUsers {
        let mut identity = facts.identity_workers.clone();
        identity.sort();
        format!(
            "{canonical}|{:?}|{:?}|{identity:?}",
            facts.principals, facts.principals_now
        )
    } else {
        canonical
    };
    hex::encode(Sha256::digest(canonical.as_bytes()))
}

/// The tunnel an address goes through, and whether its hostname choice has
/// to be set for that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelRoute<'a> {
    pub tunnel: &'a TunnelFact,
    /// A `RouteHostname` step records the choice.
    pub route: bool,
    /// Set with `route`: what the choice changes, for the user to confirm.
    pub confirmation: Option<String>,
}

/// Whether the environment's current deployment runs on the control plane,
/// so only node 0 can serve it privately (ADR-115 D6). Where it runs, not
/// which of its hostnames workers publish: a worker deployment whose last
/// public hostname went private still runs on its worker.
/// A deployment with replicas on both runs on its workers (ADR-115 D1).
pub fn runs_on_control_plane(facts: &PlanFacts) -> bool {
    facts.deployed && !facts.on_workers && !facts.some_on_workers && !facts.served_by_workers
}

/// Whether `tunnel` can carry this environment: ready, running somewhere,
/// and served by every replica (ADR-107 D4). The control plane serves every
/// deployed environment, workers only what [`PlanFacts::served_by_workers`]
/// says, and nothing is deployed yet is served once it is.
fn usable(facts: &PlanFacts, tunnel: &TunnelFact) -> bool {
    tunnel.ready
        && tunnel.has_nodes
        && (!tunnel.on_workers || !facts.deployed || facts.served_by_workers)
}

fn unusable_because(facts: &PlanFacts, tunnel: &TunnelFact) -> String {
    if !tunnel.ready {
        "is not ready".to_string()
    } else if !tunnel.has_nodes {
        "runs nowhere: run it on the control plane or on a worker".to_string()
    } else {
        format!(
            "runs on a worker, which does not serve {}",
            facts.environment_name
        )
    }
}

/// Whether any tunnel could carry this environment: through a worker that
/// serves it, or through the control plane, which serves every environment
/// (ADR-107 D4, D5).
fn tunnels_can_serve(facts: &PlanFacts) -> bool {
    !facts.deployed
        || facts.served_by_workers
        || facts.control_plane_tunnels
        || facts
            .tunnels
            .iter()
            .any(|t| t.on_control_plane && !t.on_workers)
}

/// Where a new tunnel runs: a worker that serves the environment and lets
/// Temps run a tunnel, else the control plane when it can (ADR-107 D5).
pub fn new_tunnel_node(facts: &PlanFacts) -> Option<NamedId> {
    let worker = facts
        .tunnel_workers
        .first()
        .filter(|_| !facts.deployed || facts.served_by_workers);
    worker.cloned().or_else(|| {
        facts.control_plane_tunnels.then(|| NamedId {
            id: temps_core::CONTROL_PLANE_NODE_ID,
            name: CONTROL_PLANE_NAME.to_string(),
        })
    })
}

/// How plans name the control plane as the place a tunnel runs.
pub const CONTROL_PLANE_NAME: &str = "the control plane";

/// Which tunnel carries `host`: the one that would publish it, else the
/// most specific covering one with its choice recorded and confirmed.
pub fn tunnel_route<'a>(facts: &'a PlanFacts, host: &str) -> Option<TunnelRoute<'a>> {
    let intent = Some(intent_of(facts, host));
    let find = |id: i32| facts.tunnels.iter().find(|t| t.id == id);
    if let Some(PublicationIntent::Tunnel { connector_id, .. }) = intent {
        if let Some(tunnel) = find(connector_id).filter(|t| usable(facts, t)) {
            return Some(TunnelRoute {
                tunnel,
                route: false,
                confirmation: None,
            });
        }
    }
    let tunnel = facts
        .tunnels
        .iter()
        .filter(|t| usable(facts, t))
        .filter(|t| {
            t.zone.as_deref().is_some_and(|zone| {
                covers(&t.domain, zone, host) && record_label(host, &t.domain, zone).is_ok()
            })
        })
        .max_by_key(|t| t.domain.len())?;
    let route = format!("Route `{host}` through tunnel `{}`", tunnel.name);
    let why = match intent {
        Some(PublicationIntent::ChosenOff) => "it is set to no tunnel now".to_string(),
        Some(PublicationIntent::ChosenMissing) => {
            "the tunnel chosen for it no longer exists".to_string()
        }
        Some(PublicationIntent::Tunnel {
            connector_id,
            by_choice,
        }) => match find(connector_id) {
            Some(other) if by_choice => format!(
                "it is set to tunnel `{}` now, which {}",
                other.name,
                unusable_because(facts, other)
            ),
            Some(other) => format!(
                "tunnel `{}` would publish it, but {}",
                other.name,
                unusable_because(facts, other)
            ),
            None => "the tunnel that would publish it is gone".to_string(),
        },
        // Nothing is chosen for the hostname yet: recording the choice is
        // what asking for this address under the tunnel means, and it
        // changes nobody's choice, so it needs no confirmation. The run
        // still refuses to override a choice that appears before it routes.
        Some(PublicationIntent::OnlyChosen { .. }) | Some(PublicationIntent::NoTunnel) | None => {
            return Some(TunnelRoute {
                tunnel,
                route: true,
                confirmation: None,
            });
        }
    };
    Some(TunnelRoute {
        tunnel,
        route: true,
        confirmation: Some(format!("{route}: {why}.")),
    })
}

/// ADR 058 D9's [`PublicationIntent`] for `host`: as the ingress service
/// worked it out, else the same selection over `facts` (a choice wins, then
/// the most specific automatic tunnel, the oldest on a tie).
pub fn intent_of(facts: &PlanFacts, host: &str) -> PublicationIntent {
    if let Some(intent) = facts.intents.get(host) {
        return *intent;
    }
    if let Some((_, choice)) = facts.choices.iter().find(|(h, _)| h == host) {
        return match choice {
            None => PublicationIntent::ChosenOff,
            Some(id) if facts.tunnels.iter().any(|t| t.id == *id) => PublicationIntent::Tunnel {
                connector_id: *id,
                by_choice: true,
            },
            Some(_) => PublicationIntent::ChosenMissing,
        };
    }
    let candidates: Vec<&TunnelFact> = facts
        .tunnels
        .iter()
        .filter(|t| {
            t.zone
                .as_deref()
                .is_some_and(|zone| covers(&t.domain, zone, host))
        })
        .collect();
    let automatic = candidates
        .iter()
        .filter(|t| t.auto_publish)
        .max_by(|a, b| a.domain.len().cmp(&b.domain.len()).then(b.id.cmp(&a.id)));
    match (automatic, candidates.first()) {
        (Some(t), _) => PublicationIntent::Tunnel {
            connector_id: t.id,
            by_choice: false,
        },
        (None, Some(t)) => PublicationIntent::OnlyChosen { connector_id: t.id },
        (None, None) => PublicationIntent::NoTunnel,
    }
}

/// For a new tunnel: what routing `host` through it changes, when the
/// hostname has a choice already.
pub fn new_tunnel_confirmation(facts: &PlanFacts, host: &str) -> Option<String> {
    match Some(intent_of(facts, host)) {
        Some(PublicationIntent::ChosenOff) => Some(format!(
            "Route `{host}` through the new tunnel: it is set to no tunnel now."
        )),
        Some(PublicationIntent::ChosenMissing) => Some(format!(
            "Route `{host}` through the new tunnel: the tunnel chosen for it no longer exists."
        )),
        Some(PublicationIntent::Tunnel {
            by_choice: true, ..
        }) => Some(format!(
            "Route `{host}` through the new tunnel instead of the one chosen for it."
        )),
        _ => None,
    }
}

/// The most specific managed zone an address is in, whatever its scope:
/// the zone the DNS service writes through (`find_provider_for_domain`).
fn containing_zone<'a>(address: &str, zones: &'a [ZoneFact]) -> Option<&'a ZoneFact> {
    zones
        .iter()
        .filter(|z| z.contains(address))
        .max_by_key(|z| z.domain.len())
}

/// The most specific managed zone an address is in, when its provider's
/// scope admits it; a less specific zone never stands in (see
/// [`zone_scoped_out`]).
pub fn zone_for<'a>(address: &str, zones: &'a [ZoneFact]) -> Option<&'a ZoneFact> {
    containing_zone(address, zones).filter(|z| z.admits(address))
}

/// The most specific managed zone `address` is in, when its provider may
/// not write it, being limited to a record scope that leaves it out.
/// Temps cannot point such an address at anything through DNS: the user
/// adds its record, or picks an address in the scope.
pub fn zone_scoped_out<'a>(address: &str, zones: &'a [ZoneFact]) -> Option<&'a ZoneFact> {
    containing_zone(address, zones).filter(|z| !z.admits(address))
}

/// Why Temps cannot write `shown`'s records in `zone`.
pub fn scoped_out_reason(zone: &ZoneFact, shown: &str) -> String {
    let scope = zone
        .record_scope
        .as_ref()
        .map(|s| s.describe())
        .unwrap_or_default();
    format!(
        "{} manages {} but may only write records under {scope}, so Temps cannot write \
         {shown}'s DNS record. Use an address under {scope}, or widen what {} may manage \
         under DNS providers.",
        zone.provider_name,
        zone.name(),
        zone.provider_name
    )
}

/// The zone for an address no provider manages yet: its last two labels.
/// Verifying the domain with the provider tells when that is wrong.
pub fn guess_zone(address: &str) -> String {
    let labels: Vec<&str> = address.split('.').collect();
    labels[labels.len().saturating_sub(2)..].join(".")
}

/// The domain a new tunnel takes: the zone when the address is right under
/// it (Cloudflare's free certificate covers `*.zone`), else the address's
/// parent.
pub fn tunnel_domain_for(address: &str, zone: &str) -> String {
    match address.strip_suffix(&format!(".{zone}")) {
        Some(label) if !label.contains('.') => zone.to_string(),
        _ => address
            .split_once('.')
            .map(|(_, parent)| parent.to_string())
            .unwrap_or_else(|| zone.to_string()),
    }
}

/// A tunnel name from its domain that no other tunnel has.
pub fn unique_tunnel_name(domain: &str, taken: &[String]) -> String {
    let mut base: String = domain
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    base.truncate(40);
    let base = if base.is_empty() {
        "tunnel".to_string()
    } else {
        base
    };
    let taken: HashSet<String> = taken.iter().map(|n| n.to_ascii_lowercase()).collect();
    if !taken.contains(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|name| !taken.contains(name))
        .unwrap_or(base)
}

/// The first label of a suggested address.
pub(crate) fn suggested_label(facts: &PlanFacts) -> String {
    let project = facts.project_slug.to_ascii_lowercase();
    let env = facts.environment_slug.to_ascii_lowercase();
    if matches!(env.as_str(), "production" | "prod" | "main" | "") {
        project
    } else {
        format!("{project}-{env}")
    }
}

/// Whether `host` is the console's or the public ingress's own address,
/// which an app is never served at: never suggested, as it is refused.
pub(crate) fn is_platform_host(facts: &PlanFacts, host: &str) -> bool {
    facts
        .platform_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host))
}

/// An address under a domain the cluster already has, preferring a tunnel's,
/// that nothing uses yet.
pub fn suggest_address(facts: &PlanFacts) -> Option<String> {
    let label = suggested_label(facts);
    let usable_tunnels = facts
        .tunnels
        .iter()
        .filter(|t| usable(facts, t) && t.zone.is_some())
        .map(|t| t.domain.clone());
    let zones = facts
        .zones
        .iter()
        .filter(|z| z.verified)
        .flat_map(ZoneFact::suggestion_domains);
    usable_tunnels
        .chain(zones)
        .map(|domain| format!("{label}.{domain}"))
        .find(|candidate| {
            !facts.taken_elsewhere.contains(candidate)
                && !facts.attached_here.contains(candidate)
                && !is_platform_host(facts, candidate)
        })
}

/// What applying an option needs on top of `projects:write`.
pub fn permissions_for(kind: PlanOptionKind) -> Vec<Permission> {
    match kind {
        PlanOptionKind::ExistingTunnel => vec![Permission::SettingsWrite],
        PlanOptionKind::DirectManagedDns => {
            vec![Permission::DnsProvidersWrite, Permission::DomainsCreate]
        }
        PlanOptionKind::NewTunnel | PlanOptionKind::NewTunnelWithToken => {
            vec![Permission::SettingsWrite, Permission::DnsProvidersWrite]
        }
        PlanOptionKind::DirectManualDns => vec![Permission::DomainsCreate],
        PlanOptionKind::PrivateWorker => {
            vec![Permission::DnsProvidersWrite, Permission::DomainsCreate]
        }
        // No DNS record, no certificate: the address row only.
        PlanOptionKind::TailscaleServe | PlanOptionKind::TailscaleService => {
            vec![Permission::DomainsCreate]
        }
        // Saving the OAuth client is a cluster-wide setting.
        PlanOptionKind::TailscaleServiceWithCredential => {
            vec![Permission::SettingsWrite, Permission::DomainsCreate]
        }
        PlanOptionKind::TunnelEnvironmentHosts => vec![Permission::SettingsWrite],
    }
}

/// What the opt-in to a tunnel's environment hosts says first (ADR 068).
pub const ENVIRONMENT_HOSTS_WARNING: &str = "Every environment, including preview environments \
     named after branches, gets a public DNS name under the tunnel's domain: branch names \
     become public, and each name's certificate appears in Certificate Transparency logs.";

/// The tunnel whose environment hosts would give this environment `host`
/// (ADR 068 D3): `host` is `<its label>.<tunnel domain>` (or
/// `<its label>-<suffix>.<tunnel domain>` for a tunnel with a host suffix),
/// the tunnel can publish, its environment hosts are off, and no other
/// tunnel's are on.
pub fn environment_hosts_tunnel<'a>(facts: &'a PlanFacts, host: &str) -> Option<&'a TunnelFact> {
    let label = facts.environment_host_label.as_deref()?;
    if facts.tunnels.iter().any(|t| t.environment_hosts) {
        return None;
    }
    // Hosts are never generated for an environment with a restricted
    // address (ADR 068 Security), nor offered as the way to make one: they
    // are public, and a signed-in plan would publish them without a gate.
    if facts.audience != Audience::Public
        || facts.audiences.iter().any(|(_, a)| *a != Audience::Public)
    {
        return None;
    }
    facts.tunnels.iter().find(|t| {
        usable(facts, t)
            && t.zone.is_some()
            && host
                == super::environment_hosts::natural_host(
                    &super::environment_hosts::tunnel_label(label, t.host_suffix.as_deref()),
                    &t.domain,
                )
    })
}

/// How `tunnel` names environment hosts: `<environment>.<domain>`, or
/// `<environment>-<suffix>.<domain>` with a host suffix.
fn environment_host_pattern(tunnel: &TunnelFact) -> String {
    let domain = tunnel.domain.trim_end_matches('.').to_ascii_lowercase();
    match tunnel.host_suffix.as_deref().filter(|s| !s.is_empty()) {
        Some(suffix) => format!("<environment>-{suffix}.{domain}"),
        None => format!("<environment>.{domain}"),
    }
}

fn address_field(suggested: Option<&str>) -> SetupField {
    SetupField {
        key: FIELD_ADDRESS.to_string(),
        label: "Address".to_string(),
        help: Some("The hostname people will open, on a domain you own.".to_string()),
        kind: FieldKind::Text,
        required: true,
        placeholder: Some(suggested.unwrap_or("myapp.example.com").to_string()),
    }
}

/// The Cloudflare token template link for a tunnel (ADR 064 D8): Zone · Zone ·
/// Read, Zone · DNS · Edit and Account · Cloudflare Tunnel · Edit filled in.
/// `argotunnel` is the dashboard's key for the tunnel permission; Cloudflare's
/// template docs don't list it, and the dashboard drops a key it doesn't know,
/// so if it ever stops matching the form still opens with the two Zone
/// permissions and the guide's checklist shows the missing one.
pub fn cloudflare_token_url() -> String {
    // [{"key":"zone","type":"read"},{"key":"dns","type":"edit"},
    //  {"key":"argotunnel","type":"edit"}], URL-encoded.
    "https://dash.cloudflare.com/profile/api-tokens?permissionGroupKeys=\
     %5B%7B%22key%22%3A%22zone%22%2C%22type%22%3A%22read%22%7D%2C%7B%22key%22%3A%22dns%22%2C\
     %22type%22%3A%22edit%22%7D%2C%7B%22key%22%3A%22argotunnel%22%2C%22type%22%3A%22edit%22\
     %7D%5D&accountId=*&zoneId=all&name=Temps"
        .to_string()
}

/// The Cloudflare token template link for DNS only: Zone · Zone · Read and
/// Zone · DNS · Edit, without the tunnel permission a DNS-only token
/// doesn't need.
pub fn cloudflare_dns_token_url() -> String {
    // [{"key":"zone","type":"read"},{"key":"dns","type":"edit"}], URL-encoded.
    "https://dash.cloudflare.com/profile/api-tokens?permissionGroupKeys=\
     %5B%7B%22key%22%3A%22zone%22%2C%22type%22%3A%22read%22%7D%2C%7B%22key%22%3A%22dns%22%2C\
     %22type%22%3A%22edit%22%7D%5D&accountId=*&zoneId=all&name=Temps"
        .to_string()
}

fn token_field() -> SetupField {
    SetupField {
        key: FIELD_TOKEN.to_string(),
        label: "Cloudflare API token".to_string(),
        help: Some(format!(
            "Create one at {} with Zone · Zone · Read, Zone · DNS · Edit and Account · \
             Cloudflare Tunnel · Edit filled in; limit Account Resources to the account that \
             holds this address and Zone Resources to its zone only. For HTTPS only on standard ports, also add {} and {} \
             (optional: without them the address is still published). Temps checks it before \
             creating anything and stores it encrypted.",
            cloudflare_token_url(),
            EdgeRulePurpose::HttpsRedirect.permission(),
            EdgeRulePurpose::StandardPorts.permission(),
        )),
        kind: FieldKind::Secret,
        required: true,
        placeholder: None,
    }
}

fn provider_field() -> SetupField {
    SetupField {
        key: FIELD_DNS_PROVIDER.to_string(),
        label: "Cloudflare account".to_string(),
        help: Some("The account whose token creates the tunnel and its DNS record.".to_string()),
        kind: FieldKind::DnsProvider {
            provider_type: Some("cloudflare".to_string()),
        },
        required: true,
        placeholder: None,
    }
}

pub(crate) fn step(kind: StepKind, label: impl Into<String>) -> PlanStep {
    PlanStep {
        kind,
        label: label.into(),
    }
}

struct OptionDraft {
    kind: PlanOptionKind,
    title: String,
    description: String,
    actions: u8,
    way_in: String,
    steps: Vec<PlanStep>,
    fields: Vec<SetupField>,
    warnings: Vec<String>,
    confirmation: Option<String>,
}

/// The tunnel whose domain covers `host` most specifically.
pub fn covering_tunnel<'a>(facts: &'a PlanFacts, host: &str) -> Option<&'a TunnelFact> {
    facts
        .tunnels
        .iter()
        .filter(|t| {
            t.zone.as_deref().is_some_and(|zone| {
                covers(&t.domain, zone, host) && record_label(host, &t.domain, zone).is_ok()
            })
        })
        .max_by_key(|t| t.domain.len())
}

/// The direct ingress a certificate through HTTP-01 can be issued on: it
/// answers on port 80 and passed its last check.
pub fn http01_direct(facts: &PlanFacts) -> Option<&DirectIngress> {
    facts
        .directs
        .iter()
        .find(|d| d.takes_port_80 && d.check_failed.is_none() && !d.ips.is_empty())
}

/// The direct ingress a certificate through DNS-01 can be issued for: it
/// has an address and passed its last check. Port 80 does not matter, so a
/// server behind a CDN's proxy or a firewall qualifies.
pub fn dns01_direct(facts: &PlanFacts) -> Option<&DirectIngress> {
    facts
        .directs
        .iter()
        .find(|d| d.check_failed.is_none() && !d.ips.is_empty())
        .filter(|d| {
            d.ips
                .iter()
                .all(|ip| temps_core::known_proxies::known_proxy(*ip).is_none())
        })
}

/// The direct ingress a direct option uses, by the challenge it issues the
/// certificate with: DNS-01 when the zone is managed, HTTP-01 otherwise.
pub fn direct_for(facts: &PlanFacts, kind: PlanOptionKind) -> Option<&DirectIngress> {
    match kind {
        PlanOptionKind::DirectManagedDns => dns01_direct(facts),
        _ => http01_direct(facts),
    }
}

/// How the record a direct option writes is served, for its step label.
/// How the record Temps writes for `host` in `zone` is served, as a step
/// says it. `proxied` is what the write asks for.
fn proxy_state(zone: &ZoneFact, host: &str, proxied: bool) -> String {
    let provider = &zone.provider_name;
    let default = if proxied == zone.proxied_by_default {
        ", as the zone's default"
    } else {
        ""
    };
    if !zone.can_proxy() {
        "(DNS only)".to_string()
    } else if below_free_certificate(host, &zone.name()) {
        format!("(DNS only: {provider}'s free certificate does not cover it proxied)")
    } else if proxied {
        format!("(proxied by {provider}{default})")
    } else {
        format!("(DNS only: {provider}'s proxy off{default})")
    }
}

/// Whether the record Temps writes for `host` in `zone` may be proxied, and
/// whether it is by default. Cloudflare's free certificate covers one level
/// below the zone only, so a deeper proxied record fails TLS at its edge
/// and the write is refused (ADR 031); such a record is DNS only.
fn dns_proxy_choices(zone: &ZoneFact, host: &str) -> (bool, bool) {
    if !zone.can_proxy() || below_free_certificate(host, &zone.name()) {
        (false, false)
    } else {
        (true, zone.proxied_by_default)
    }
}

/// The choice between a proxied and a DNS-only record for `host`, the
/// zone's default first.
fn dns_proxy_field(zone: &ZoneFact, host: &str, ip: std::net::IpAddr, default: bool) -> SetupField {
    let provider = &zone.provider_name;
    let proxied = FieldChoice {
        value: DNS_PROXIED.to_string(),
        label: format!("Proxied through {provider}"),
        help: Some(format!(
            "{host} resolves to {provider}'s addresses: visitors connect to {provider}, which \
             forwards to {ip}, so the server's address stays out of DNS."
        )),
    };
    let dns_only = FieldChoice {
        value: DNS_ONLY.to_string(),
        label: "DNS only".to_string(),
        help: Some(format!(
            "{host} resolves to {ip}: visitors connect to the server directly."
        )),
    };
    SetupField {
        key: FIELD_DNS_PROXY.to_string(),
        label: "How the record is served".to_string(),
        help: Some(format!(
            "Left unanswered: {}, as {} is set to.",
            if default { "proxied" } else { "DNS only" },
            zone.name()
        )),
        kind: FieldKind::Choice {
            choices: if default {
                vec![proxied, dns_only]
            } else {
                vec![dns_only, proxied]
            },
        },
        required: false,
        placeholder: Some(if default { DNS_PROXIED } else { DNS_ONLY }.to_string()),
    }
}

/// Whether the record an applied `option` writes is proxied: the answer,
/// else the default the plan showed. `None` for an option that writes no
/// record through a zone; `Some(false)` when the option offers no choice
/// (the provider cannot proxy, or the host is below its free certificate);
/// `Err` for an answer the option does not offer.
pub fn chosen_dns_proxy(option: &PlanOption, answer: Option<&str>) -> Result<Option<bool>, String> {
    if option.kind != PlanOptionKind::DirectManagedDns {
        return Ok(None);
    }
    let Some(field) = option.fields.iter().find(|f| f.key == FIELD_DNS_PROXY) else {
        return Ok(Some(false));
    };
    let value = answer
        .map(str::trim)
        .filter(|a| !a.is_empty())
        .or(field.placeholder.as_deref())
        .unwrap_or_default();
    match value {
        DNS_PROXIED => Ok(Some(true)),
        DNS_ONLY => Ok(Some(false)),
        other => Err(format!(
            "`{other}` is not one of the choices for how the record is served: \
             `{DNS_PROXIED}`, `{DNS_ONLY}`."
        )),
    }
}

/// Say in the DNS record step how the record is served, once the choice is
/// known at apply.
pub fn place_dns_proxy_note(steps: &mut [PlanStep], zone: &ZoneFact, host: &str, proxied: bool) {
    for step in steps
        .iter_mut()
        .filter(|s| s.kind == StepKind::SetDnsRecord)
    {
        if let Some(at) = step.label.rfind(" (") {
            step.label.truncate(at);
        }
        step.label = format!("{} {}", step.label, proxy_state(zone, host, proxied));
    }
}

/// A DNS-only record in a zone whose provider could proxy it publishes the
/// server's address and lets visitors bypass the proxy. Behind an origin
/// lock (a firewall that admits only the proxy) they are refused outright.
/// Said whenever it applies, more firmly when the console itself is
/// reached through that proxy, which is how such setups look.
fn dns_only_warning(
    facts: &PlanFacts,
    shown: &str,
    ip: std::net::IpAddr,
    zone: &ZoneFact,
) -> Option<String> {
    let (offered, proxied) = dns_proxy_choices(zone, shown);
    if !offered || proxied {
        return None;
    }
    let console_behind_proxy = facts.control_plane_hosts.iter().flatten().any(|h| {
        h.ips
            .iter()
            .any(|ip| temps_core::known_proxies::known_proxy(*ip).is_some())
    });
    let lead = if console_behind_proxy {
        format!(
            "This console is reached through {}'s proxy, but ",
            zone.provider_name
        )
    } else {
        String::new()
    };
    let record = format!(
        "{lead}{shown}'s record will be DNS only: visitors connect straight to {ip}, \
         bypassing {provider}, and a firewall that admits only {provider} (an origin lock) \
         refuses them.",
        provider = zone.provider_name
    );
    Some(format!(
        "{} To keep it behind Cloudflare, turn on \"Proxy through Cloudflare\" for {} on \
         {}'s page under DNS providers, then plan again.",
        capitalize(&record),
        zone.domain,
        zone.provider_name
    ))
}

fn capitalize(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// Why no tunnel can carry the environment: it runs on the control plane,
/// workers serve none of it, and the control plane cannot run a tunnel
/// itself (ADR-107 D5).
fn tunnel_unserved(facts: &PlanFacts) -> Option<PlanBlocked> {
    (!tunnels_can_serve(facts)).then(|| PlanBlocked {
        reason: format!(
            "{} runs on the control plane, and a tunnel on a worker only carries what \
             workers serve. A tunnel on the control plane would carry it, but {} Deploy it \
             to a worker to put it behind a tunnel there, or run cloudflared yourself in \
             front of Temps' proxy and point it at this server.",
            facts.environment_name,
            control_plane_tunnel_refusal(facts)
        ),
        action: None,
    })
}

/// For the Access refusal: why the control plane's own tunnel is not an
/// option either, when that is the reason (ADR-107 D5).
fn access_refusal_suffix(facts: &PlanFacts) -> String {
    if facts.control_plane_tunnels {
        return String::new();
    }
    format!(
        " A tunnel on the control plane is not an option: {}",
        control_plane_tunnel_refusal(facts)
    )
}

/// Why the control plane cannot run a tunnel, as a sentence.
fn control_plane_tunnel_refusal(facts: &PlanFacts) -> String {
    match facts.control_plane_tunnel_refusal.as_deref() {
        Some(why) => {
            let why = why.trim_end_matches('.');
            let mut chars = why.chars();
            let first = chars
                .next()
                .map(|c| c.to_lowercase().to_string())
                .unwrap_or_default();
            format!("{first}{}.", chars.as_str())
        }
        None => "this server cannot run one.".to_string(),
    }
}

/// Why nothing can serve the environment: it runs on the control plane, a
/// tunnel only carries what workers serve, and the control plane has no
/// public address DNS could point at. Says what its hosts resolve to, so a
/// console reached over a tailnet or a LAN reads as the cause.
fn control_plane_unaddressed(facts: &PlanFacts) -> Option<PlanBlocked> {
    let hosts = facts.control_plane_hosts.as_ref()?;
    let found = if let Some(refusal) = &facts.control_plane_refusal {
        refusal.clone()
    } else if hosts.is_empty() {
        "it has no edge target, and the server could not detect its own public address".to_string()
    } else {
        format!(
            "it has no edge target address, the server could not detect its own public \
             address, and {}",
            hosts
                .iter()
                .map(describe_control_plane_host)
                .collect::<Vec<_>>()
                .join("; ")
        )
    };
    let tunnel = if facts.control_plane_tunnels {
        "Put it behind a Cloudflare Tunnel on the control plane, which needs no public \
         address, or set the edge target to the control plane's public address."
            .to_string()
    } else {
        format!(
            "A tunnel on a worker only carries what workers serve, so set the edge target to \
             the control plane's public address, or deploy {} to a worker.",
            facts.environment_name
        )
    };
    Some(PlanBlocked {
        reason: format!(
            "{env} runs on the control plane, which has no public address to point DNS at: \
             {found}. {tunnel}",
            env = facts.environment_name
        ),
        action: Some(
            ReachAction::new(ActionKind::OpenIngress, "Set the edge target")
                .with_href(EDGE_TARGET_SETTINGS_PATH),
        ),
    })
}

/// `console.example.com resolves to 100.64.0.7, a carrier-grade NAT
/// address`, or `10.0.0.5 is a private network address`.
fn describe_control_plane_host(host: &ControlPlaneHost) -> String {
    if let Ok(ip) = host.host.parse::<std::net::IpAddr>() {
        return format!("{ip} is {}", describe_scope(address_scope(ip)));
    }
    if host.ips.is_empty() {
        return format!("{} does not resolve", host.host);
    }
    let ips = host
        .ips
        .iter()
        .map(|ip| match temps_core::known_proxies::known_proxy(*ip) {
            Some(proxy) => format!(
                "{ip}, {proxy}'s edge (the hostname is behind {proxy}'s proxy, so its address \
                 is not this server's)"
            ),
            None => format!("{ip}, {}", describe_scope(address_scope(*ip))),
        })
        .collect::<Vec<_>>()
        .join(" and ");
    format!("{} resolves to {ips}", host.host)
}

fn describe_scope(scope: AddressScope) -> &'static str {
    match scope {
        AddressScope::Public => "a public address",
        AddressScope::Private => "a private network address",
        AddressScope::Cgnat => "a carrier-grade NAT address, such as Tailscale's",
        AddressScope::Local => "a local address",
    }
}

/// Why no tunnel can carry the environment although workers serve it: an IP
/// allow list of only private ranges governs it, which no visitor through a
/// tunnel can match (ADR 064 D9). `address` names the tunnel when one would
/// carry it.
fn tunnel_into_private_rule(
    facts: &PlanFacts,
    address: Option<&str>,
    shown: &str,
) -> Option<String> {
    let rule = facts.private_rule.as_ref()?;
    if !tunnels_can_serve(facts) {
        return None;
    }
    let through = address
        .and_then(|host| {
            tunnel_route(facts, host).or_else(|| {
                covering_tunnel(facts, host).map(|tunnel| TunnelRoute {
                    tunnel,
                    route: false,
                    confirmation: None,
                })
            })
        })
        .map(|r| format!("tunnel `{}`", r.tunnel.name))
        .unwrap_or_else(|| "a tunnel".to_string());
    Some(format!(
        "No tunnel is offered: {} The rule is {}.",
        private_allow_list_message(&through, &rule.cidr, shown),
        rule.rule
    ))
}

/// Whether `facts.audience` can work for the environment before the user
/// asks for an address (ADR 069 D3): the plan with no address, reduced to
/// the ways in it offers. Stores nothing. A `tailnet_users` audience is
/// judged before anyone is listed: on whether any way in can tell who a
/// visitor is.
pub fn choice(facts: &PlanFacts, providers: &ProviderRegistry) -> AudienceChoice {
    let unasked = PlanFacts {
        requested: None,
        ..facts.clone()
    };
    let planned = match providers.planner(unasked.audience) {
        Some(planner) => planner.choice_plan(&unasked),
        None => plan(&unasked, providers),
    };
    let available = !planned.options.is_empty();
    // A way in left out while another still fits, said where the user
    // chooses rather than after they typed an address.
    let not_offered = if available && !unasked.audience.is_private() {
        let tunnel_offered = planned
            .options
            .iter()
            .any(|o| o.way_in.starts_with("tunnel:"));
        let shown = planned.address.as_deref().unwrap_or("the address");
        let private_rule = tunnel_into_private_rule(&unasked, planned.address.as_deref(), shown)
            .map(|reason| PlanBlocked {
                reason,
                action: None,
            });
        tunnel_unserved(&unasked)
            .into_iter()
            .chain(private_rule)
            .filter(|_| !tunnel_offered)
            .collect()
    } else {
        Vec::new()
    };
    AudienceChoice {
        audience: unasked.audience,
        gate: (unasked.audience == Audience::SignedIn).then_some(unasked.gate),
        available,
        blocked: if available { None } else { planned.blocked },
        suggested_address: planned.address,
        ways_in: planned
            .options
            .into_iter()
            .map(|o| WayInChoice {
                kind: o.kind,
                title: o.title,
                way_in: o.way_in,
                recommended: o.recommended,
            })
            .collect(),
        not_offered,
    }
}

/// A provider's part of planning (ADR-117 D3): the audiences it plans
/// whole, for the ways in only it offers there. The first registered
/// provider that plans an audience plans it; offering two providers' ways
/// in side by side arrives with the second provider that needs it.
pub trait ProviderPlan: Send + Sync {
    /// Whether it plans addresses for `audience`.
    fn plans(&self, audience: Audience) -> bool;
    /// The address a plan for `facts.audience` is for: as asked, else a
    /// suggestion. `Err` with why the address asked for cannot be used.
    fn address(&self, facts: &PlanFacts) -> Result<Option<String>, String>;
    /// The plan for `facts`.
    fn plan(&self, facts: &PlanFacts) -> ReachabilityPlan;
    /// What [`choice`] reduces to the ways in offered, before an address
    /// is asked for.
    fn choice_plan(&self, facts: &PlanFacts) -> ReachabilityPlan {
        self.plan(facts)
    }
}

/// The plan for `facts`.
pub fn plan(facts: &PlanFacts, providers: &ProviderRegistry) -> ReachabilityPlan {
    let mut blocked_reasons: Vec<PlanBlocked> = Vec::new();
    let gate = (facts.audience == Audience::SignedIn).then_some(facts.gate);
    let empty = |audience, address, address_error, blocked| ReachabilityPlan {
        plan_id: None,
        fingerprint: None,
        expires_at: None,
        audience,
        gate,
        address,
        address_error,
        options: Vec::new(),
        blocked: Some(blocked),
        principals: Vec::new(),
    };

    if let Some(blocked) = facts
        .requested
        .as_deref()
        .map(str::trim)
        .and_then(|host| unchangeable_audience(facts, host))
    {
        return empty(facts.audience, facts.requested.clone(), None, blocked);
    }
    // An audience a provider plans whole (ADR-117 D3).
    if let Some(planner) = providers.planner(facts.audience) {
        return planner.plan(facts);
    }
    // Without one, a private address can still use a worker's own private
    // listener (ADR 064 D5).
    if facts.audience == Audience::Private {
        let ask_address = facts
            .requested
            .as_deref()
            .is_none_or(|r| r.trim().is_empty());
        return match planned_address(facts) {
            Ok(address) => plan_listener(facts, address, ask_address),
            Err(error) => private_blocked(
                facts.requested.clone(),
                Some(error.clone()),
                PlanBlocked {
                    reason: error,
                    action: None,
                },
            ),
        };
    }
    if !matches!(facts.audience, Audience::Public | Audience::SignedIn) {
        return empty(
            facts.audience,
            facts.requested.clone(),
            None,
            PlanBlocked {
                reason: format!(
                    "Temps cannot plan an address {} here. Choose public, for people who \
                     sign in, or only your private network.",
                    AddressAudience {
                        audience: facts.audience,
                        ..AddressAudience::default()
                    }
                    .describe()
                ),
                action: None,
            },
        );
    }

    // The address: as asked, else a suggestion.
    let (address, address_error) = match planned_address(facts) {
        Ok(address) => (address, None),
        Err(error) => (None, Some(error)),
    };
    if let Some(error) = &address_error {
        return empty(
            facts.audience,
            facts.requested.clone(),
            Some(error.clone()),
            PlanBlocked {
                reason: error.clone(),
                action: None,
            },
        );
    }
    let ask_address = facts
        .requested
        .as_deref()
        .is_none_or(|r| r.trim().is_empty());
    let with_address = |mut fields: Vec<SetupField>| {
        if ask_address {
            fields.insert(0, address_field(address.as_deref()));
        }
        fields
    };
    let shown = address.clone().unwrap_or_else(|| "the address".to_string());
    let attached = address
        .as_ref()
        .is_some_and(|a| facts.attached_here.contains(a));
    let attach_label = if attached {
        format!("{shown} is already on {}", facts.environment_name)
    } else {
        format!("Attach {shown} to {}", facts.environment_name)
    };
    // B5: an address that is private now becomes public, and says so.
    let made_public = address
        .as_deref()
        .filter(|_| facts.audience == Audience::Public)
        .and_then(|host| becomes_public(facts, host));

    // A tunnel only carries what all its replicas serve (ADR-107 D4), and
    // never into an allow list its visitors cannot match (D9).
    let tunnels_possible = tunnels_can_serve(facts) && facts.private_rule.is_none();
    let d9_note = tunnel_into_private_rule(facts, address.as_deref(), &shown);
    if let Some(reason) = &d9_note {
        blocked_reasons.push(PlanBlocked {
            reason: reason.clone(),
            action: None,
        });
    }
    if let Some(unserved) = control_plane_unaddressed(facts).or_else(|| tunnel_unserved(facts)) {
        blocked_reasons.push(unserved);
    }
    let not_deployed_warning = (!facts.deployed).then(|| {
        if facts.tunnel_workers.is_empty() && facts.control_plane_tunnels {
            format!(
                "Nothing is deployed to {} yet: it is published once a deployment runs.",
                facts.environment_name
            )
        } else {
            format!(
                "Nothing is deployed to {} yet: it is published once a deployment runs on a \
                 worker.",
                facts.environment_name
            )
        }
    });
    let mut drafts: Vec<OptionDraft> = Vec::new();

    // 0. The address is this environment's host under a tunnel: one switch
    //    gives every environment its host there (ADR 068 D3, D5's fix).
    if let (Some(host), true) = (address.as_deref(), tunnels_possible) {
        if let Some(tunnel) = environment_hosts_tunnel(facts, host) {
            drafts.push(OptionDraft {
                kind: PlanOptionKind::TunnelEnvironmentHosts,
                title: format!("Give every environment an address under {}", tunnel.domain),
                description: format!(
                    "Tunnel {} publishes each environment as {}, and keeps \
                     them as environments come, go and are renamed; {host} is this one's. \
                     Cloudflare serves HTTPS.",
                    tunnel.name,
                    environment_host_pattern(tunnel)
                ),
                actions: 1,
                way_in: format!("tunnel:{}", tunnel.name),
                steps: vec![
                    step(
                        StepKind::PublishEnvironmentHosts,
                        format!("Publish every environment through tunnel {}", tunnel.name),
                    ),
                    step(
                        StepKind::WaitForPublication,
                        format!("Wait for tunnel {} to publish {host}", tunnel.name),
                    ),
                    step(StepKind::CheckReachability, format!("Check {host}")),
                ],
                fields: Vec::new(),
                warnings: not_deployed_warning.iter().cloned().collect(),
                confirmation: Some(ENVIRONMENT_HOSTS_WARNING.to_string()),
            });
        }
    }

    // 1. A tunnel that would publish the address, or one that covers it
    //    with its hostname choice set (and confirmed).
    let covering = address
        .as_deref()
        .and_then(|host| covering_tunnel(facts, host));
    let route = address
        .as_deref()
        .and_then(|host| tunnel_route(facts, host));
    if let (Some(route), true) = (&route, tunnels_possible) {
        let tunnel = route.tunnel;
        let mut steps = vec![step(StepKind::AttachDomain, attach_label.clone())];
        if route.route {
            steps.push(step(
                StepKind::RouteHostname,
                format!("Route {shown} through tunnel {}", tunnel.name),
            ));
        }
        steps.push(step(
            StepKind::WaitForPublication,
            format!("Wait for tunnel {} to publish it", tunnel.name),
        ));
        steps.push(step(StepKind::CheckReachability, format!("Check {shown}")));
        drafts.push(OptionDraft {
            kind: PlanOptionKind::ExistingTunnel,
            title: format!("Through tunnel {}", tunnel.name),
            description: format!(
                "Tunnel {} serves {}; {shown} is published through it and Cloudflare serves \
                 HTTPS.",
                tunnel.name, tunnel.domain
            ),
            actions: if route.route { 2 } else { 1 },
            way_in: format!("tunnel:{}", tunnel.name),
            steps,
            fields: with_address(Vec::new()),
            warnings: not_deployed_warning.iter().cloned().collect(),
            confirmation: route.confirmation.clone(),
        });
    } else if let (Some(tunnel), true, None) = (covering, tunnels_possible, &route) {
        blocked_reasons.push(PlanBlocked {
            reason: if !tunnel.ready {
                format!(
                    "Tunnel {} covers {shown} but is not ready yet.",
                    tunnel.name
                )
            } else if !tunnel.has_nodes {
                format!(
                    "Tunnel {} covers {shown} but runs nowhere. Run it on the control plane or \
                     on a worker first.",
                    tunnel.name
                )
            } else {
                format!(
                    "Tunnel {} covers {shown} but runs on a worker, which does not serve {}. \
                     Run it on the control plane only to carry {}.",
                    tunnel.name, facts.environment_name, facts.environment_name
                )
            },
            action: Some(
                ReachAction::new(ActionKind::OpenIngress, "Open the tunnel")
                    .with_href(INGRESS_SETUP_PATH),
            ),
        });
    }

    // A zone Temps manages takes the certificate over DNS-01, which needs
    // nothing reachable on port 80 and works behind a CDN's proxy. Only DNS
    // set by hand needs a direct ingress that answers HTTP-01.
    let managed_zone = address
        .as_deref()
        .and_then(|host| zone_for(host, &facts.zones))
        .filter(|z| z.verified);
    let direct = http01_direct(facts);
    let managed_direct = managed_zone.and_then(|_| dns01_direct(facts));
    if direct.is_none() && managed_direct.is_none() {
        if let Some(d) = facts.directs.iter().find(|d| !d.ips.is_empty()) {
            blocked_reasons.push(PlanBlocked {
                reason: if let Some(why) = &d.check_failed {
                    format!("{} failed its last reachability check: {why}", d.name)
                } else {
                    format!(
                        "{} does not answer on port 80, which a certificate through HTTP-01 \
                         needs. Let a DNS provider in Temps manage the domain's zone and the \
                         certificate comes over DNS-01 instead.",
                        d.name
                    )
                },
                action: Some(
                    ReachAction::new(ActionKind::OpenIngress, "Add a DNS provider")
                        .with_href(DNS_PROVIDERS_PATH),
                ),
            });
        }
    }

    // 2. A direct ingress with DNS Temps manages. A record already there is
    //    changed only when Temps manages it, and the plan says so.
    let existing = match (managed_direct, address.as_deref()) {
        (Some(direct), Some(host)) => planned_record(facts, host, record_type_of(direct.ips[0])),
        _ => PlannedRecord::Absent,
    };
    let dns_label = |ip: std::net::IpAddr, zone: &ZoneFact| match &existing {
        PlannedRecord::Present { record } if record.content == ip.to_string() => {
            format!("{shown} already points at {ip} in {}", zone.domain)
        }
        PlannedRecord::Present { record } => format!(
            "Change {shown} from {} to {ip} in {}",
            record.content, zone.domain
        ),
        _ => format!("Point {shown} at {ip} in {}", zone.domain),
    };
    let dns_blocked = match (&existing, managed_zone) {
        (PlannedRecord::Present { record }, Some(zone)) if !record.managed => Some(format!(
            "{shown} already has an {} record ({}) at {} that Temps did not create. Temps never \
             changes a record it does not manage: remove it there, or use another hostname.",
            record.record_type, record.content, zone.provider_name
        )),
        (PlannedRecord::Unknown, Some(zone)) => Some(format!(
            "Temps could not read {shown}'s DNS records at {} just now, so it cannot show what \
             would change. Try again in a minute.",
            zone.provider_name
        )),
        _ => None,
    };
    if let Some(reason) = &dns_blocked {
        blocked_reasons.push(PlanBlocked {
            reason: reason.clone(),
            action: None,
        });
    }
    if let (Some(direct), Some(zone), None) = (managed_direct, managed_zone, &dns_blocked) {
        let ip = direct.ips[0];
        let (proxy_offered, proxied) = dns_proxy_choices(zone, &shown);
        let mut warnings = Vec::new();
        if let Some(warning) = dns_only_warning(facts, &shown, ip, zone) {
            warnings.push(warning);
        }
        if zone.can_proxy() && !proxy_offered && zone.proxied_by_default {
            warnings.push(format!(
                "{} proxies {}'s records by default, but its free certificate covers one level \
                 below {} only: proxied, {shown} would fail TLS at {}'s edge, so its record is \
                 DNS only and visitors connect straight to {ip}.",
                zone.provider_name,
                zone.name(),
                zone.name(),
                zone.provider_name
            ));
        }
        if let PlannedRecord::Present { record } = &existing {
            if record.content != ip.to_string() {
                warnings.push(format!(
                    "{shown} points at {} now; this changes it to {ip}. Undo puts {} back while \
                     nobody else has changed it meanwhile.",
                    record.content, record.content
                ));
            }
        }
        drafts.push(OptionDraft {
            kind: PlanOptionKind::DirectManagedDns,
            title: format!("Straight to {}", direct.name),
            description: format!(
                "Temps points {shown} at {} ({ip}) through {} and issues its certificate over \
                 DNS-01, which needs no open port 80.",
                direct.name, zone.provider_name
            ),
            actions: 1,
            way_in: format!("direct:{}", direct.name),
            steps: vec![
                step(StepKind::AttachDomain, attach_label.clone()),
                step(
                    StepKind::SetDnsRecord,
                    format!(
                        "{} {}",
                        dns_label(ip, zone),
                        proxy_state(zone, &shown, proxied)
                    ),
                ),
                step(
                    StepKind::IssueCertificate,
                    format!(
                        "Issue a certificate for {shown} over DNS-01 through {}",
                        zone.provider_name
                    ),
                ),
                step(StepKind::CheckReachability, format!("Check {shown}")),
            ],
            fields: with_address(if proxy_offered {
                vec![dns_proxy_field(zone, &shown, ip, proxied)]
            } else {
                Vec::new()
            }),
            warnings,
            confirmation: None,
        });
    }

    // 3 and 4. A new tunnel, on a worker that allows it or on the control
    // plane (ADR-107 D5).
    let tunnel_worker = new_tunnel_node(facts);
    if tunnels_possible && covering.is_none() {
        match tunnel_worker.as_ref() {
            None => {
                let reason = match facts.workers_refusing.first() {
                    Some(name) => format!(
                        "No worker lets Temps run a tunnel on it: {name} keeps its public \
                         ingress to itself, and the control plane cannot run one: {}",
                        control_plane_tunnel_refusal(facts)
                    ),
                    None => format!(
                        "No active worker can run a tunnel, and the control plane cannot run \
                         one: {}",
                        control_plane_tunnel_refusal(facts)
                    ),
                };
                blocked_reasons.push(PlanBlocked {
                    reason,
                    action: Some(
                        ReachAction::new(ActionKind::RunCommand, "On a worker, as root, run")
                            .with_command("temps agent ingress delegated"),
                    ),
                });
            }
            Some(worker) => {
                let zone = address.as_deref().map(|host| {
                    zone_for(host, &facts.zones)
                        .filter(|z| z.provider_type == "cloudflare")
                        .map(|z| z.domain.trim_end_matches('.').to_ascii_lowercase())
                        .unwrap_or_else(|| guess_zone(host))
                });
                let tunnel_domain = match (address.as_deref(), zone.as_deref()) {
                    (Some(host), Some(zone)) => Some(tunnel_domain_for(host, zone)),
                    _ => None,
                };
                let mut warnings: Vec<String> = not_deployed_warning.iter().cloned().collect();
                if let (Some(domain), Some(zone)) = (&tunnel_domain, &zone) {
                    if domain != zone {
                        warnings.push(format!(
                            "Cloudflare's free certificate covers *.{zone} only, so HTTPS on \
                             {shown} needs Cloudflare's Advanced Certificate Manager. A \
                             hostname right under {zone} avoids that."
                        ));
                    }
                }
                let confirmation = address
                    .as_deref()
                    .and_then(|host| new_tunnel_confirmation(facts, host));
                let zone_shown = zone.clone().unwrap_or_else(|| "its domain".to_string());
                let domain_shown = tunnel_domain
                    .clone()
                    .unwrap_or_else(|| "its domain".to_string());
                let tail = vec![
                    step(
                        StepKind::ManageDomain,
                        format!("Let Temps manage DNS for {zone_shown}"),
                    ),
                    step(
                        StepKind::CreateTunnel,
                        format!("Create a tunnel for {domain_shown} on {}", worker.name),
                    ),
                    step(
                        StepKind::WaitForTunnel,
                        format!("Wait for {} to connect", worker.name),
                    ),
                    step(StepKind::AttachDomain, attach_label.clone()),
                    step(
                        StepKind::RouteHostname,
                        format!("Publish {shown} through the tunnel"),
                    ),
                    step(StepKind::WaitForPublication, "Wait for it to be published"),
                    step(StepKind::CheckReachability, format!("Check {shown}")),
                ];
                if facts.cloudflare_accounts.is_empty() {
                    let mut steps = vec![
                        step(StepKind::CheckToken, "Check the token's permissions"),
                        step(StepKind::SaveDnsProvider, "Add the Cloudflare account"),
                    ];
                    steps.extend(tail);
                    drafts.push(OptionDraft {
                        kind: PlanOptionKind::NewTunnelWithToken,
                        title: format!("Through a new Cloudflare Tunnel on {}", worker.name),
                        description: format!(
                            "Paste a Cloudflare API token; Temps creates a tunnel on {} and \
                             publishes {shown} through it. Nothing opens a port.",
                            worker.name
                        ),
                        actions: 3,
                        way_in: "tunnel:new".to_string(),
                        steps,
                        fields: with_address(vec![token_field()]),
                        warnings,
                        confirmation,
                    });
                } else {
                    let account_known = address
                        .as_deref()
                        .and_then(|host| zone_for(host, &facts.zones))
                        .is_some_and(|z| z.provider_type == "cloudflare")
                        || facts.cloudflare_accounts.len() == 1;
                    let fields = if account_known {
                        Vec::new()
                    } else {
                        vec![provider_field()]
                    };
                    drafts.push(OptionDraft {
                        kind: PlanOptionKind::NewTunnel,
                        title: format!("Create a tunnel on {}", worker.name),
                        description: format!(
                            "Temps creates a Cloudflare Tunnel on {} for {domain_shown} and \
                             publishes {shown} through it. Nothing opens a port.",
                            worker.name
                        ),
                        actions: 2,
                        way_in: "tunnel:new".to_string(),
                        steps: tail,
                        fields: with_address(fields),
                        warnings,
                        confirmation,
                    });
                }
            }
        }
    }

    // 5. A direct ingress, DNS set by the user.
    if let (Some(direct), None) = (direct, managed_zone) {
        let ip = direct.ips[0];
        drafts.push(OptionDraft {
            kind: PlanOptionKind::DirectManualDns,
            title: format!("Straight to {}, with a DNS record you add", direct.name),
            description: format!(
                "Add an A record for {shown} pointing at {ip}; Temps waits for it, then \
                 issues the certificate."
            ),
            actions: 2,
            way_in: format!("direct:{}", direct.name),
            steps: vec![
                step(StepKind::AttachDomain, attach_label),
                step(
                    StepKind::ShowDnsRecord,
                    format!("Add an A record for {shown} pointing at {ip}"),
                ),
                step(
                    StepKind::IssueCertificate,
                    format!("Issue a certificate for {shown}"),
                ),
                step(StepKind::CheckReachability, format!("Check {shown}")),
            ],
            fields: with_address(Vec::new()),
            warnings: Vec::new(),
            confirmation: None,
        });
    }

    // A provider limited to a record scope that leaves the address out
    // can write none of its records: only the record the user adds is left,
    // and it says why.
    if let Some(zone) = address
        .as_deref()
        .and_then(|host| zone_scoped_out(host, &facts.zones))
    {
        let reason = scoped_out_reason(zone, &shown);
        drafts.retain(|d| d.kind == PlanOptionKind::DirectManualDns);
        for draft in &mut drafts {
            draft.warnings.push(reason.clone());
        }
        blocked_reasons.insert(
            0,
            PlanBlocked {
                reason,
                action: Some(
                    ReachAction::new(ActionKind::OpenIngress, "Open DNS providers")
                        .with_href(DNS_PROVIDERS_PATH),
                ),
            },
        );
    }

    if let Some(warning) = &made_public {
        for draft in &mut drafts {
            let at = draft
                .steps
                .iter()
                .position(|s| s.kind == StepKind::AttachDomain)
                .map_or(0, |i| i + 1);
            draft.steps.insert(
                at,
                step(StepKind::SetAudience, format!("Make {shown} public")),
            );
            draft.warnings.insert(0, warning.clone());
        }
    }
    if let Some(host) = address.as_deref() {
        for draft in &mut drafts {
            add_edge_rule_steps(facts, host, draft);
        }
    }
    if facts.audience == Audience::SignedIn {
        if facts.gate == GateKind::CloudflareAccess {
            if let Err(blocked) = access_drafts(facts, &shown, &mut drafts) {
                return empty(facts.audience, address, None, blocked);
            }
        }
        signed_in_drafts(facts, address.as_deref(), &shown, &mut drafts);
    }
    let options: Vec<PlanOption> = drafts
        .into_iter()
        .enumerate()
        .map(|(index, draft)| PlanOption {
            kind: draft.kind,
            title: draft.title,
            description: draft.description,
            actions: draft.actions,
            recommended: index == 0,
            way_in: draft.way_in,
            steps: draft.steps,
            fields: draft.fields,
            warnings: draft.warnings,
            confirmation: draft.confirmation,
            required_permissions: permissions_for(draft.kind)
                .iter()
                .map(ToString::to_string)
                .collect(),
        })
        .collect();
    let mut options = options;
    if let Some(note) = &d9_note {
        for option in &mut options {
            option.warnings.push(note.clone());
        }
    }
    let blocked = if options.is_empty() {
        Some(
            blocked_reasons.into_iter().next().unwrap_or(PlanBlocked {
                reason:
                    "Nothing in this cluster can take public traffic yet: no tunnel, no worker \
                     that allows one, and no direct ingress."
                        .to_string(),
                action: Some(
                    ReachAction::new(ActionKind::OpenIngress, "Set up ingress")
                        .with_href(INGRESS_SETUP_PATH),
                ),
            }),
        )
    } else {
        None
    };
    ReachabilityPlan {
        plan_id: None,
        fingerprint: None,
        expires_at: None,
        audience: facts.audience,
        gate,
        address,
        address_error: None,
        options,
        blocked,
        principals: Vec::new(),
    }
}

/// Said on every option that adds the Cloudflare edge rules (ADR 070 D3).
pub fn edge_rules_warning(host: &str) -> String {
    format!(
        "Temps adds two Cloudflare rules for {host} only: a redirect from http:// to https:// \
         (the token needs {}) and a WAF rule refusing Cloudflare's other ports such as 8080 \
         and 8443 (the token needs {}; it can change every WAF custom rule in the zone). \
         Without a permission Temps still publishes {host} and says which one is missing.",
        EdgeRulePurpose::HttpsRedirect.permission(),
        EdgeRulePurpose::StandardPorts.permission(),
    )
}

/// What a tunnel address may answer besides HTTPS, as offered for `host`
/// (ADR 070 D1): the choices, and the one taken when the user does not
/// answer, which is the address's recorded choice, else HTTPS only. A
/// hostname below the free certificate's reach cannot be HTTPS only:
/// redirecting it to an HTTPS address without a certificate would take it
/// down.
pub fn http_policy_choices(facts: &PlanFacts, host: &str) -> (Vec<HttpPolicy>, HttpPolicy) {
    // Only a zone Temps knows: a managed one, else the covering tunnel's.
    // A guess (the last two labels) is wrong for `example.co.uk` and would
    // refuse HTTPS only to every address in it; with no known zone the run
    // checks the zone Cloudflare names before adding the redirect.
    let zone = zone_for(host, &facts.zones)
        .map(|z| z.domain.clone())
        .or_else(|| covering_tunnel(facts, host).and_then(|t| t.zone.clone()))
        .map(|z| z.trim_end_matches('.').to_ascii_lowercase());
    let allowed: Vec<HttpPolicy> = if zone
        .as_deref()
        .is_some_and(|zone| below_free_certificate(host, zone))
    {
        vec![HttpPolicy::AllowHttp, HttpPolicy::AllowAll]
    } else {
        HttpPolicy::ALL.to_vec()
    };
    let default = facts
        .http_policies
        .get(host)
        .copied()
        .filter(|p| allowed.contains(p))
        .unwrap_or(allowed[0]);
    (allowed, default)
}

/// Whether an option publishes its address through a Cloudflare tunnel,
/// and so offers the HTTPS-only choice (ADR 070).
pub fn offers_http_policy(kind: PlanOptionKind) -> bool {
    matches!(
        kind,
        PlanOptionKind::ExistingTunnel
            | PlanOptionKind::NewTunnel
            | PlanOptionKind::NewTunnelWithToken
    )
}

fn http_policy_field(host: &str, allowed: &[HttpPolicy], default: HttpPolicy) -> SetupField {
    let label = |policy: HttpPolicy| match policy {
        HttpPolicy::HttpsOnly => "HTTPS only (recommended)".to_string(),
        HttpPolicy::AllowHttp => "Also plain HTTP on port 80".to_string(),
        HttpPolicy::AllowAll => "Also plain HTTP, and Cloudflare's other ports".to_string(),
    };
    let help = |policy: HttpPolicy| match policy {
        HttpPolicy::HttpsOnly => format!(
            "http://{host} redirects to HTTPS and Cloudflare's other ports (8080, 8443, …) \
             are refused, with two Cloudflare rules for this hostname only."
        ),
        HttpPolicy::AllowHttp => format!(
            "http://{host} serves the app unencrypted; only Cloudflare's other ports are \
             refused."
        ),
        HttpPolicy::AllowAll => format!(
            "No Cloudflare rule: {host} answers plain HTTP and on every port Cloudflare \
             proxies."
        ),
    };
    SetupField {
        key: FIELD_HTTP_POLICY.to_string(),
        label: "What it answers".to_string(),
        help: Some(format!(
            "Left unanswered: {}. Temps keeps the choice on the address, so making it \
             reachable again offers the same. Choosing less than before leaves the rules an \
             earlier run added; undo that run to remove them.",
            label(default)
        )),
        kind: FieldKind::Choice {
            choices: allowed
                .iter()
                .map(|p| FieldChoice {
                    value: p.as_str().to_string(),
                    label: label(*p),
                    help: Some(help(*p)),
                })
                .collect(),
        },
        required: false,
        placeholder: Some(default.as_str().to_string()),
    }
}

/// The steps an option publishing `host` through a tunnel takes for
/// `policy` (ADR 070 D1): the rules it wants, before the address is
/// attached, and recording the choice right after.
pub fn http_policy_steps(host: &str, policy: HttpPolicy) -> (Vec<PlanStep>, PlanStep) {
    let mut rules = Vec::new();
    if policy.wants(EdgeRulePurpose::HttpsRedirect) {
        rules.push(step(
            StepKind::RedirectToHttps,
            format!(
                "Redirect http://{host} to HTTPS, with a Cloudflare redirect rule for this \
                 hostname only"
            ),
        ));
    }
    if policy.wants(EdgeRulePurpose::StandardPorts) {
        rules.push(step(
            StepKind::StandardPortsOnly,
            format!(
                "Refuse {host} on Cloudflare's other ports (8080, 8443, …), with a Cloudflare \
                 WAF rule for this hostname only"
            ),
        ));
    }
    let record = step(
        StepKind::SetHttpPolicy,
        format!("Keep {host} at {}", policy.describe()),
    );
    (rules, record)
}

/// Put `policy`'s steps into `steps`: rules before attaching, the record
/// right after. Any earlier policy steps are replaced, in the places `plan`
/// gives them: the rules ahead of an Access app made just before attaching,
/// the record after an audience set just after it, so applying a choice
/// keeps the order the plan showed.
pub fn place_http_policy_steps(steps: &mut Vec<PlanStep>, host: &str, policy: HttpPolicy) {
    steps.retain(|s| {
        !matches!(
            s.kind,
            StepKind::RedirectToHttps | StepKind::StandardPortsOnly | StepKind::SetHttpPolicy
        )
    });
    let (rules, record) = http_policy_steps(host, policy);
    let attach = steps.iter().position(|s| s.kind == StepKind::AttachDomain);
    let mut at = attach.unwrap_or(0);
    if at > 0 && steps[at - 1].kind == StepKind::AccessApp {
        at -= 1;
    }
    let count = rules.len();
    for (offset, added) in rules.into_iter().enumerate() {
        steps.insert(at + offset, added);
    }
    let after = match attach.map(|i| i + count) {
        Some(attach) if steps.get(attach + 1).map(|s| s.kind) == Some(StepKind::SetAudience) => {
            attach + 2
        }
        Some(attach) => attach + 1,
        None => at + count,
    };
    steps.insert(after.min(steps.len()), record);
}

/// The HTTPS-only choice an applied `option` takes (ADR 070 D1): the
/// answer, else the default the plan showed. `None` for an option that
/// offers no choice; `Err` for an answer the option does not offer.
pub fn chosen_http_policy(
    option: &PlanOption,
    answer: Option<&str>,
) -> Result<Option<HttpPolicy>, String> {
    let Some(field) = option.fields.iter().find(|f| f.key == FIELD_HTTP_POLICY) else {
        return Ok(None);
    };
    let FieldKind::Choice { choices } = &field.kind else {
        return Ok(None);
    };
    let offered: Vec<HttpPolicy> = choices
        .iter()
        .filter_map(|c| HttpPolicy::parse(&c.value))
        .collect();
    let value = answer.or(field.placeholder.as_deref()).unwrap_or_default();
    match HttpPolicy::parse(value).filter(|p| offered.contains(p)) {
        Some(policy) => Ok(Some(policy)),
        None => Err(format!(
            "`{value}` is not one of the choices for what the address answers: {}.",
            offered
                .iter()
                .map(|p| format!("`{}`", p.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// ADR 070 D1: an option that publishes `host` through a Cloudflare tunnel
/// asks what the address answers besides HTTPS, HTTPS only by default, and
/// shows the steps of the default.
fn add_edge_rule_steps(facts: &PlanFacts, host: &str, draft: &mut OptionDraft) {
    if !offers_http_policy(draft.kind) {
        return;
    }
    let (allowed, default) = http_policy_choices(facts, host);
    place_http_policy_steps(&mut draft.steps, host, default);
    draft
        .fields
        .push(http_policy_field(host, &allowed, default));
    if !allowed.contains(&HttpPolicy::HttpsOnly) {
        draft.warnings.push(format!(
            "HTTPS only is not offered for {host}: Cloudflare's free certificate covers one \
             level below the zone only, and a redirect to an HTTPS address without a \
             certificate would take {host} down. Once HTTPS works on it, add a redirect rule \
             in Cloudflare (Rules → Redirect Rules)."
        ));
    }
    if let Some(exposure) = default.exposure(host) {
        draft.warnings.push(exposure);
    }
    if default.wants(EdgeRulePurpose::StandardPorts) {
        draft.warnings.push(edge_rules_warning(host));
    }
}

/// What a Cloudflare Access plan changes in the drafts (ADR 065 D9): only
/// ways in through a tunnel stay, since Access sees nothing else, and the
/// app in front of the address is used as found or created before the
/// address is attached. `Err` when no option can be offered.
fn access_drafts(
    facts: &PlanFacts,
    shown: &str,
    drafts: &mut Vec<OptionDraft>,
) -> Result<(), PlanBlocked> {
    let before = drafts.len();
    drafts.retain(|d| d.way_in.starts_with("tunnel"));
    let dropped = before - drafts.len();
    if drafts.is_empty() {
        return Err(PlanBlocked {
            reason: format!(
                "Cloudflare Access only sees traffic that comes through a Cloudflare tunnel, \
                 and no tunnel can carry {shown} here.{} Add a worker that allows a tunnel, \
                 or use the Temps sign-in instead.",
                access_refusal_suffix(facts)
            ),
            action: Some(
                ReachAction::new(ActionKind::OpenIngress, "Set up ingress")
                    .with_href(INGRESS_SETUP_PATH),
            ),
        });
    }
    let (step_label, fields, warning) = match access_choice(facts) {
        AccessChoice::NoProvider => {
            return Err(PlanBlocked {
                reason: "No Cloudflare Access token is saved. Add one with Access: Apps and \
                         Policies Edit and Access: Organizations, Identity Providers, and Groups \
                         Read, then plan again."
                    .to_string(),
                action: Some(
                    ReachAction::new(ActionKind::OpenIngress, "Add a Cloudflare Access token")
                        .with_href(ACCESS_SETUP_PATH),
                ),
            })
        }
        AccessChoice::Unreadable { provider, error } => {
            return Err(PlanBlocked {
                reason: format!(
                    "Temps could not read the Access applications of {}, so it cannot tell \
                     whether one already protects {shown}: {error} Try again.",
                    provider.name
                ),
                action: Some(
                    ReachAction::new(ActionKind::OpenIngress, "Check the Access token")
                        .with_href(ACCESS_SETUP_PATH),
                ),
            })
        }
        AccessChoice::Existing { provider, app } => (
            format!(
                "Use Cloudflare Access app {} ({}) in front of {shown}",
                app.name, provider.name
            ),
            Vec::new(),
            format!(
                "Access app {} already protects {shown}: Temps uses it as it is and never \
                 edits or deletes it. Its policies decide who gets in.",
                app.name
            ),
        ),
        AccessChoice::Create(providers) => {
            let mut fields = Vec::new();
            if providers.len() > 1 {
                fields.push(SetupField {
                    key: FIELD_ACCESS_PROVIDER.to_string(),
                    label: "Cloudflare Access account".to_string(),
                    help: Some("The account the Access app is created in.".to_string()),
                    kind: FieldKind::Choice {
                        choices: providers
                            .iter()
                            .map(|p| FieldChoice {
                                value: p.id.to_string(),
                                label: p.name.clone(),
                                help: None,
                            })
                            .collect(),
                    },
                    required: true,
                    placeholder: None,
                });
            }
            fields.extend(access_policy_fields());
            (
                format!("Create a Cloudflare Access app for {shown}"),
                fields,
                format!(
                    "Cloudflare Access decides who can open {shown}: only the email addresses \
                     and domains you give get in. Undo deletes the app again unless someone \
                     edited it in Cloudflare."
                ),
            )
        }
    };
    for draft in drafts.iter_mut() {
        let at = draft
            .steps
            .iter()
            .position(|s| s.kind == StepKind::AttachDomain)
            .unwrap_or(0);
        draft
            .steps
            .insert(at, step(StepKind::AccessApp, step_label.clone()));
        draft.fields.extend(fields.iter().cloned());
        draft.warnings.insert(0, warning.clone());
        if dropped > 0 {
            draft.warnings.push(
                "Ways in that reach Temps directly are not offered: Cloudflare Access only \
                 sees traffic that comes through a Cloudflare tunnel."
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Who a new Access app lets in.
fn access_policy_fields() -> Vec<SetupField> {
    vec![
        SetupField {
            key: FIELD_ACCESS_EMAILS.to_string(),
            label: "Email addresses".to_string(),
            help: Some("People who may open it, one email address each.".to_string()),
            kind: FieldKind::TextList,
            required: false,
            placeholder: Some("ana@example.com".to_string()),
        },
        SetupField {
            key: FIELD_ACCESS_EMAIL_DOMAINS.to_string(),
            label: "Email domains".to_string(),
            help: Some(
                "Everyone with an email address at these domains. Give at least one address \
                 or domain."
                    .to_string(),
            ),
            kind: FieldKind::TextList,
            required: false,
            placeholder: Some("example.com".to_string()),
        },
    ]
}

/// Who a new Access app lets in, from an apply's answers: lists of
/// strings (or one comma-separated string).
pub fn access_policy_answer(
    answers: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<AccessPolicyAnswer, String> {
    let list = |key: &str| -> Result<Vec<String>, String> {
        match answers.get(key) {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::String(text)) => {
                Ok(text.split([',', '\n']).map(str::to_string).collect())
            }
            Some(serde_json::Value::Array(values)) => values
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("{key} must be a list of text values."))
                })
                .collect(),
            Some(_) => Err(format!("{key} must be a list of text values.")),
        }
    };
    let answer = AccessPolicyAnswer {
        emails: list(FIELD_ACCESS_EMAILS)?,
        email_domains: list(FIELD_ACCESS_EMAIL_DOMAINS)?,
    }
    .normalized();
    match answer.problem() {
        Some(problem) => Err(problem),
        None => Ok(answer),
    }
}

/// An address whose current audience this version cannot serve is left as
/// it is: a run would otherwise widen it, and its undo could not write the
/// value back (ADR 065 D6).
fn unchangeable_audience(facts: &PlanFacts, host: &str) -> Option<PlanBlocked> {
    let (_, current) = facts
        .audiences
        .iter()
        .find(|(a, _)| a.eq_ignore_ascii_case(host))?;
    (!current.is_served()).then(|| PlanBlocked {
        reason: format!(
            "{host} is set to an audience this version of Temps cannot serve ({}), so it is \
             left as it is. Change it with the version that set it, or choose another \
             hostname.",
            AddressAudience {
                audience: *current,
                ..AddressAudience::default()
            }
            .describe()
        ),
        action: None,
    })
}

/// What a signed-in plan adds to every way in (ADR 065 D7): the gate is
/// set right after the address is attached, before anything publishes it,
/// so no listener serves it open; who may sign in is asked; and a password
/// the environment already has is said to apply as well.
fn signed_in_drafts(
    facts: &PlanFacts,
    address: Option<&str>,
    shown: &str,
    drafts: &mut [OptionDraft],
) {
    let current = address.and_then(|host| {
        facts
            .audiences
            .iter()
            .find(|(a, _)| a.eq_ignore_ascii_case(host))
            .map(|(_, audience)| *audience)
    });
    let access = facts.gate == GateKind::CloudflareAccess;
    let mut warnings = vec![if access {
        format!(
            "Only people Cloudflare Access lets in can open {shown}, and only through the \
             tunnel. Changing who can open it needs a recent password or passkey \
             confirmation."
        )
    } else {
        format!(
            "Only people who sign in to Temps, with access to this project (and on the list, \
             if you give one), can open {shown}. Everyone else gets the Temps sign-in. \
             Changing who can open it needs a recent password or passkey confirmation."
        )
    }];
    if current == Some(Audience::Private) {
        warnings.push(format!(
            "{shown} is private now. This puts it on a public way in behind the sign-in: \
             anyone allowed to sign in can open it from anywhere, not only from your private \
             network."
        ));
    }
    if let Some(warning) = still_open_warning(facts, address, shown) {
        warnings.push(warning);
    }
    if facts.password_protected {
        warnings.push(format!(
            "{} also has password protection. Both apply: visitors sign in first, then enter \
             the password.",
            facts.environment_name
        ));
    }
    let label = if access {
        format!("Let only people Cloudflare Access admits open {shown}")
    } else {
        format!("Put the Temps sign-in in front of {shown}")
    };
    for draft in drafts.iter_mut() {
        let at = draft
            .steps
            .iter()
            .position(|s| s.kind == StepKind::AttachDomain)
            .map_or(0, |i| i + 1);
        draft
            .steps
            .insert(at, step(StepKind::SetAudience, label.clone()));
        if !access {
            draft.fields.extend(gate_list_fields());
        }
        for (index, warning) in warnings.iter().enumerate() {
            draft.warnings.insert(index, warning.clone());
        }
    }
}

/// The sign-in is per address: every other public way to the same app
/// stays open to anyone, and the plan names each one rather than imply the
/// app is behind the sign-in. `None` when there is no other.
fn still_open_warning(facts: &PlanFacts, address: Option<&str>, shown: &str) -> Option<String> {
    let mut open: Vec<&str> = facts
        .audiences
        .iter()
        .filter(|(host, audience)| {
            *audience == Audience::Public && address.is_none_or(|a| !a.eq_ignore_ascii_case(host))
        })
        .map(|(host, _)| host.as_str())
        .chain(facts.service_addresses.iter().map(String::as_str))
        .collect();
    open.sort_unstable();
    open.dedup();
    if open.is_empty() {
        return None;
    }
    let list = open.join(", ");
    Some(format!(
        "The sign-in covers {shown} only. The same app stays open to anyone at {list}. Make \
         those signed-in or detach them if they shouldn't be public; the generated address \
         and Compose service addresses can't be signed-in yet."
    ))
}

/// Who may sign in, besides having access to the project: both optional.
fn gate_list_fields() -> Vec<SetupField> {
    vec![
        SetupField {
            key: FIELD_GATE_TEAMS.to_string(),
            label: "Only these teams".to_string(),
            help: Some(
                "Leave empty to let everyone with access to the project sign in.".to_string(),
            ),
            kind: FieldKind::Teams,
            required: false,
            placeholder: None,
        },
        SetupField {
            key: FIELD_GATE_USERS.to_string(),
            label: "Only these people".to_string(),
            help: Some(
                "People who may sign in even when they are in none of the teams above.".to_string(),
            ),
            kind: FieldKind::Users,
            required: false,
            placeholder: None,
        },
    ]
}

/// The list a signed-in apply was answered with: team and user ids, as
/// numbers or numeric strings. `None` for no list.
pub fn gate_allow_answer(
    answers: &std::collections::BTreeMap<String, serde_json::Value>,
) -> Result<Option<temps_core::gate::GateAllowList>, String> {
    let ids = |key: &str, what: &str| -> Result<Vec<i32>, String> {
        match answers.get(key) {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::Array(values)) => values
                .iter()
                .map(|v| {
                    v.as_i64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                        .and_then(|id| i32::try_from(id).ok())
                        .filter(|id| *id > 0)
                        .ok_or_else(|| format!("{what} must be a list of {what} ids ({key})."))
                })
                .collect(),
            Some(_) => Err(format!("{what} must be a list of {what} ids ({key}).")),
        }
    };
    let list = temps_core::gate::GateAllowList {
        teams: ids(FIELD_GATE_TEAMS, "teams")?,
        users: ids(FIELD_GATE_USERS, "users")?,
    }
    .normalized();
    Ok((!list.is_empty()).then_some(list))
}

/// When `host` is attached here as a private address: what making it
/// public exposes, in words (ADR 064 Security).
pub fn becomes_public(facts: &PlanFacts, host: &str) -> Option<String> {
    let (_, audience) = facts.audiences.iter().find(|(a, _)| a == host)?;
    if *audience == Audience::Public {
        return None;
    }
    if *audience == Audience::SignedIn {
        return Some(format!(
            "{host} is for people who sign in now. This makes it public: the sign-in in \
             front of it goes, and anyone on the internet can open {host} and everything {} \
             serves there. It needs a recent password or passkey confirmation.",
            facts.environment_name
        ));
    }
    let range = facts
        .private_ranges
        .iter()
        .find(|(a, _)| a == host)
        .and_then(|(_, r)| r.clone());
    Some(format!(
        "{host} is {} now. This makes it public: anyone on the internet can open {host} and \
         everything {} serves there, not only devices on your private network. It needs a \
         recent password or passkey confirmation.",
        match range {
            Some(range) => format!("private to {range}"),
            None => "private".to_string(),
        },
        facts.environment_name
    ))
}

/// A private plan that offers nothing, and why.
pub(crate) fn private_blocked(
    address: Option<String>,
    address_error: Option<String>,
    blocked: PlanBlocked,
) -> ReachabilityPlan {
    ReachabilityPlan {
        plan_id: None,
        fingerprint: None,
        expires_at: None,
        audience: Audience::Private,
        gate: None,
        address,
        address_error,
        options: Vec::new(),
        blocked: Some(blocked),
        principals: Vec::new(),
    }
}

/// The plan for a private address on a worker's private listener (ADR 064
/// D5): DNS in a zone Temps manages, a DNS-01 certificate.
pub(crate) fn plan_listener(
    facts: &PlanFacts,
    address: Option<String>,
    ask_address: bool,
) -> ReachabilityPlan {
    let blocked_plan = private_blocked;
    let block = |reason: String, action: Option<ReachAction>| PlanBlocked { reason, action };
    let shown = address.clone().unwrap_or_else(|| "the address".to_string());

    // ADR-115 D6: what the control plane runs, this machine serves, once
    // the operator lets it.
    let on_control_plane = runs_on_control_plane(facts);
    if on_control_plane && facts.private_workers.is_empty() {
        return blocked_plan(
            address,
            None,
            block(
                format!(
                    "{} runs on this machine, which serves private addresses only once you \
                     allow it. Serve them from this machine on its private network (Tailscale, \
                     WireGuard, your LAN…), then plan again.",
                    facts.environment_name
                ),
                Some(
                    ReachAction::new(
                        ActionKind::ServePrivately,
                        "Serve private addresses from this machine",
                    )
                    .with_command(crate::reachability::service::CONTROL_PLANE_PRIVATE_COMMAND),
                ),
            ),
        );
    }

    let Some((worker, ip)) = private_worker(facts) else {
        // Temps cannot open a listener on someone's private network; the
        // worker's owner does, on the worker.
        let reason_action = match (
            facts.private_workers.first(),
            &facts.suggested_private_worker,
        ) {
            (Some(w), _) if w.id == temps_core::CONTROL_PLANE_NODE_ID => {
                let reason = format!(
                    "This machine is allowed to serve private addresses, but does not yet: {}",
                    w.error
                        .clone()
                        .unwrap_or_else(|| "it is not bound on a private address.".to_string())
                );
                return blocked_plan(address, None, block(reason, None));
            }
            (Some(w), _) => (
                format!(
                    "{} is in private mode, but its private listener is not running: {}",
                    w.name,
                    w.error
                        .clone()
                        .unwrap_or_else(|| "it is not bound on a private address.".to_string())
                ),
                ReachAction::new(
                    ActionKind::RunCommand,
                    format!("On {}, as root, run", w.name),
                )
                .with_command(PRIVATE_COMMAND),
            ),
            (None, Some(name)) => (
                format!(
                    "No worker listens on your private network yet, and Temps cannot turn that \
                     on by itself: the worker's owner does. Run the command on {name}, then \
                     plan again."
                ),
                ReachAction::new(ActionKind::RunCommand, format!("On {name}, as root, run"))
                    .with_command(PRIVATE_COMMAND),
            ),
            (None, None) => (
                "A private address is served by a worker on your private network, and this \
                 cluster has no active worker. Add one with `--ingress private --listen \
                 tailscale` on its join command."
                    .to_string(),
                ReachAction::new(ActionKind::OpenIngress, "Add a worker")
                    .with_href("/settings/nodes"),
            ),
        };
        return blocked_plan(address, None, block(reason_action.0, Some(reason_action.1)));
    };
    // ADR 065 D1: Serve on 443 of the same Tailscale address would take
    // the listener's traffic.
    if worker.tailscale {
        if let Some(entry) = facts.serve_entries.iter().find(|e| {
            e.node_id == worker.id
                && e.via == temps_entities::audience::via::TAILSCALE_SERVE
                && !e.removing
        }) {
            return blocked_plan(
                address,
                None,
                block(
                    tailnet_messages::serve_exclusive(
                        &worker.name,
                        &entry.hostname,
                        &ip.to_string(),
                    ),
                    None,
                ),
            );
        }
    }
    let range = worker
        .range(ip)
        .map(|r| r.replace(',', ", "))
        .unwrap_or_else(|| "its private network".to_string());
    let network = if worker.tailscale {
        "Tailscale".to_string()
    } else {
        range.clone()
    };

    let Some(zone) = address
        .as_deref()
        .and_then(|host| zone_for(host, &facts.zones))
        .filter(|z| z.verified)
    else {
        let zones: Vec<String> = facts
            .zones
            .iter()
            .filter(|z| z.verified)
            .map(|z| z.domain.clone())
            .collect();
        return blocked_plan(
            address,
            None,
            block(
                format!(
                    "Temps points {shown} at {}'s private address and gets its certificate over \
                     DNS-01, and both need its zone managed by a DNS provider in Temps. Add \
                     the zone under DNS providers{}.",
                    worker.name,
                    if zones.is_empty() {
                        String::new()
                    } else {
                        format!(", or use a hostname under {}", zones.join(", "))
                    }
                ),
                Some(
                    ReachAction::new(ActionKind::OpenIngress, "Add a DNS provider")
                        .with_href("/dns-providers"),
                ),
            ),
        );
    };
    let host = address.clone().unwrap_or_default();
    let record_type = record_type_of(ip);
    let existing = planned_record(facts, &host, record_type);
    match &existing {
        PlannedRecord::Present { record } if !record.managed => {
            return blocked_plan(
                address,
                None,
                block(
                    format!(
                        "{shown} already has an {} record ({}) at {} that Temps did not create. \
                         Temps never changes a record it does not manage: remove it there, or \
                         use another hostname.",
                        record.record_type, record.content, zone.provider_name
                    ),
                    None,
                ),
            )
        }
        PlannedRecord::Unknown => {
            return blocked_plan(
                address,
                None,
                block(
                    format!(
                        "Temps could not read {shown}'s DNS records at {} just now, so it cannot \
                         show what would change. Try again in a minute.",
                        zone.provider_name
                    ),
                    None,
                ),
            )
        }
        _ => {}
    }
    let attached = facts.attached_here.contains(&host);
    let attach_label = if attached {
        format!("{shown} is already on {}", facts.environment_name)
    } else {
        format!("Attach {shown} to {}", facts.environment_name)
    };
    let dns_label = match &existing {
        PlannedRecord::Present { record } if record.content == ip.to_string() => {
            format!("{shown} already points at {ip} in {}", zone.domain)
        }
        PlannedRecord::Present { record } => format!(
            "Change {shown} from {} to {ip} in {}",
            record.content, zone.domain
        ),
        _ => format!(
            "Point {shown} at {ip} ({}'s private address) in {}",
            worker.name, zone.domain
        ),
    };
    let mut warnings = vec![format!(
        "This adds a public DNS record: anyone can look up {shown} and see that it exists and \
         that it points at {ip}, an address inside your network. Nobody outside {range} can \
         connect to it, but the name and the internal address are no longer secret."
    )];
    if let PlannedRecord::Present { record } = &existing {
        if record.content != ip.to_string() {
            warnings.push(format!(
                "{shown} points at {} now; this changes it to {ip}. Undo puts {} back while \
                 nobody else has changed it meanwhile.",
                record.content, record.content
            ));
        }
    }
    if attached
        && facts
            .audiences
            .iter()
            .any(|(a, au)| a == &host && *au == Audience::Public)
    {
        warnings.push(format!(
            "{shown} is public now. This makes it private: only devices on {network} can open \
             it, and anyone else who uses it loses access. It needs a recent password or \
             passkey confirmation."
        ));
    }
    if !facts.deployed {
        warnings.push(format!(
            "Nothing is deployed to {} yet: it answers once a deployment runs on a worker.",
            facts.environment_name
        ));
    }
    let mut fields = Vec::new();
    if ask_address {
        fields.push(address_field(address.as_deref()));
    }
    let option = PlanOption {
        kind: PlanOptionKind::PrivateWorker,
        title: format!("Only my private network, through {}", worker.name),
        description: format!(
            "{} answers {shown} on its private address {ip} ({network}); only devices in \
             {range} can connect. Temps points {shown} there through {} and issues its \
             certificate over DNS-01, which needs nothing reachable from the internet.",
            worker.name, zone.provider_name
        ),
        actions: 1,
        recommended: true,
        way_in: format!("private:{}", worker.name),
        steps: vec![
            step(StepKind::AttachDomain, attach_label),
            step(
                StepKind::SetAudience,
                format!("Make {shown} private to {range} on {}", worker.name),
            ),
            step(StepKind::SetDnsRecord, dns_label),
            step(
                StepKind::IssueCertificate,
                format!("Issue a certificate for {shown} over DNS-01"),
            ),
            step(
                StepKind::CheckReachability,
                format!("Check {shown} from {} and from outside", worker.name),
            ),
        ],
        fields,
        warnings,
        confirmation: None,
        required_permissions: permissions_for(PlanOptionKind::PrivateWorker)
            .iter()
            .map(ToString::to_string)
            .collect(),
    };
    ReachabilityPlan {
        plan_id: None,
        fingerprint: None,
        expires_at: None,
        audience: Audience::Private,
        gate: None,
        address,
        address_error: None,
        options: vec![option],
        blocked: None,
        principals: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::tailscale::{self, TailscaleFactory};

    /// [`super::plan`] with the providers that ship with Temps.
    fn plan(facts: &PlanFacts) -> ReachabilityPlan {
        super::plan(facts, &ProviderRegistry::builtin())
    }

    /// [`super::choice`] with the providers that ship with Temps.
    fn choice(facts: &PlanFacts) -> AudienceChoice {
        super::choice(facts, &ProviderRegistry::builtin())
    }

    /// [`super::address_for_audience`] with the providers that ship with
    /// Temps.
    fn address_for_audience(facts: &PlanFacts) -> Result<Option<String>, String> {
        super::address_for_audience(facts, &ProviderRegistry::builtin())
    }

    fn tunnel(name: &str, domain: &str, zone: &str) -> TunnelFact {
        TunnelFact {
            id: 1,
            name: name.into(),
            provider: "cloudflare_tunnel".into(),
            dns_provider_id: Some(3),
            domain: domain.into(),
            zone: Some(zone.into()),
            ready: true,
            has_nodes: true,
            on_control_plane: false,
            on_workers: true,
            auto_publish: true,
            environment_hosts: false,
            host_suffix: None,
        }
    }

    fn zone(domain: &str, provider_type: &str) -> ZoneFact {
        ZoneFact {
            provider_id: 3,
            provider_name: "cf".into(),
            provider_type: provider_type.into(),
            domain: domain.into(),
            verified: true,
            auto_manage: true,
            proxied_by_default: false,
            record_scope: None,
        }
    }

    fn direct(takes_port_80: bool) -> DirectIngress {
        DirectIngress {
            name: "edge-1".into(),
            node_id: Some(9),
            ips: vec!["203.0.113.5".parse().expect("ip")],
            takes_port_80,
            check_failed: None,
        }
    }

    fn worker() -> NamedId {
        NamedId {
            id: 2,
            name: "master".into(),
        }
    }

    fn base() -> PlanFacts {
        PlanFacts {
            audience: Audience::Public,
            project_slug: "myapp".into(),
            environment_slug: "production".into(),
            environment_name: "production".into(),
            deployed: true,
            served_by_workers: true,
            ..Default::default()
        }
    }

    fn kinds(plan: &ReachabilityPlan) -> Vec<PlanOptionKind> {
        plan.options.iter().map(|o| o.kind).collect()
    }

    /// ADR 065 D6: an address whose audience this version cannot serve is
    /// never changed by a run, in either direction.
    #[test]
    fn an_address_with_an_audience_this_version_cannot_serve_is_left_alone() {
        for requested in [Audience::Public, Audience::Private] {
            let facts = PlanFacts {
                audience: requested,
                requested: Some("app.example.com".into()),
                attached_here: vec!["app.example.com".into()],
                audiences: vec![(
                    "app.example.com".into(),
                    Audience::parse("a_future_audience"),
                )],
                zones: vec![zone("example.com", "cloudflare")],
                ..base()
            };
            let plan = plan(&facts);
            assert!(plan.options.is_empty(), "{requested:?}");
            let blocked = plan.blocked.expect("blocked");
            assert!(
                blocked.reason.contains("newer version"),
                "{}",
                blocked.reason
            );
        }
    }

    /// ADR 065 D7: a signed-in plan is a public plan with the sign-in put
    /// in front of the address right after it is attached, and the
    /// optional list of who may sign in.
    #[test]
    fn a_signed_in_plan_puts_the_sign_in_in_front_after_attaching() {
        let facts = PlanFacts {
            audience: Audience::SignedIn,
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        assert!(plan.blocked.is_none(), "{:?}", plan.blocked);
        assert!(!plan.options.is_empty());
        for option in &plan.options {
            let kinds: Vec<StepKind> = option.steps.iter().map(|s| s.kind).collect();
            let gate = kinds
                .iter()
                .position(|k| *k == StepKind::SetAudience)
                .expect("a SetAudience step");
            if let Some(attach) = kinds.iter().position(|k| *k == StepKind::AttachDomain) {
                assert_eq!(gate, attach + 1, "{kinds:?}");
            }
            let keys: Vec<&str> = option.fields.iter().map(|f| f.key.as_str()).collect();
            assert!(keys.contains(&FIELD_GATE_TEAMS) && keys.contains(&FIELD_GATE_USERS));
            assert!(option
                .fields
                .iter()
                .filter(|f| f.key == FIELD_GATE_TEAMS || f.key == FIELD_GATE_USERS)
                .all(|f| !f.required));
            assert!(option.warnings[0].contains("Only people who sign in"));
            assert!(!option
                .warnings
                .iter()
                .any(|w| w.contains("password protection")));
        }
    }

    /// The sign-in is per address: a plan never implies the app is behind
    /// it while the generated hostname or a Compose service name still
    /// opens it for anyone.
    #[test]
    fn a_signed_in_plan_names_every_address_that_stays_open() {
        let facts = PlanFacts {
            audience: Audience::SignedIn,
            requested: Some("app.example.com".into()),
            attached_here: vec!["app.example.com".into()],
            audiences: vec![
                ("app.example.com".into(), Audience::Public),
                ("shop-prod.apps.example.net".into(), Audience::Public),
                ("lan.example.com".into(), Audience::Private),
                ("team.example.com".into(), Audience::SignedIn),
            ],
            service_addresses: vec!["api--shop-prod.apps.example.net".into()],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        let option = plan.options.first().expect("an option");
        let warning = option
            .warnings
            .iter()
            .find(|w| w.contains("stays open to anyone"))
            .unwrap_or_else(|| panic!("{:?}", option.warnings));
        assert!(
            warning.contains("api--shop-prod.apps.example.net, shop-prod.apps.example.net"),
            "{warning}"
        );
        // Not the address being signed in, nor ones that are not public.
        assert!(!warning.contains(" app.example.com,"), "{warning}");
        assert!(!warning.contains("lan.example.com"), "{warning}");
        assert!(!warning.contains("team.example.com"), "{warning}");

        let alone = PlanFacts {
            audiences: vec![("app.example.com".into(), Audience::Public)],
            service_addresses: vec![],
            ..facts
        };
        let plan = super::plan(&alone, &ProviderRegistry::builtin());
        let option = plan.options.first().expect("an option");
        assert!(
            !option.warnings.iter().any(|w| w.contains("stays open")),
            "{:?}",
            option.warnings
        );
    }

    #[test]
    fn a_signed_in_plan_says_password_protection_also_applies() {
        let facts = PlanFacts {
            audience: Audience::SignedIn,
            password_protected: true,
            requested: Some("app.example.com".into()),
            attached_here: vec!["app.example.com".into()],
            audiences: vec![("app.example.com".into(), Audience::Private)],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        let option = plan.options.first().expect("an option");
        assert!(
            option.warnings.iter().any(|w| w.contains("Both apply")),
            "{:?}",
            option.warnings
        );
        assert!(
            option.warnings.iter().any(|w| w.contains("is private now")),
            "{:?}",
            option.warnings
        );
        // Signed in is not public: no "this makes it public" warning.
        assert!(!option
            .warnings
            .iter()
            .any(|w| w.contains("This makes it public")));
    }

    #[test]
    fn gate_list_answers_take_positive_ids_and_drop_an_empty_list() {
        use serde_json::json;
        let answers = |teams: serde_json::Value, users: serde_json::Value| {
            std::collections::BTreeMap::from([
                (FIELD_GATE_TEAMS.to_string(), teams),
                (FIELD_GATE_USERS.to_string(), users),
            ])
        };
        assert_eq!(
            gate_allow_answer(&std::collections::BTreeMap::new()),
            Ok(None)
        );
        assert_eq!(
            gate_allow_answer(&answers(json!([]), json!(null))),
            Ok(None)
        );
        let list = gate_allow_answer(&answers(json!([3, "1", 3]), json!(["7"])))
            .expect("valid")
            .expect("a list");
        assert_eq!(list.teams, vec![1, 3]);
        assert_eq!(list.users, vec![7]);
        for bad in [
            json!([0]),
            json!([-2]),
            json!(["x"]),
            json!("1,2"),
            json!([1.5]),
        ] {
            assert!(
                gate_allow_answer(&answers(bad.clone(), json!([]))).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_existing_tunnel_wins_and_suggests_an_address_under_it() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            cloudflare_accounts: vec![NamedId {
                id: 3,
                name: "cf".into(),
            }],
            tunnel_workers: vec![worker()],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(plan.address.as_deref(), Some("myapp.example.com"));
        // A covering tunnel makes a new one pointless; direct comes second.
        assert_eq!(
            kinds(&plan),
            vec![
                PlanOptionKind::ExistingTunnel,
                PlanOptionKind::DirectManagedDns
            ]
        );
        let first = &plan.options[0];
        assert!(first.recommended && !plan.options[1].recommended);
        assert_eq!(first.actions, 1);
        assert_eq!(first.way_in, "tunnel:homelab");
        // Automatic publishing: no hostname choice to make.
        assert!(!first
            .steps
            .iter()
            .any(|s| s.kind == StepKind::RouteHostname));
        assert_eq!(first.fields[0].key, FIELD_ADDRESS);
    }

    /// ADR 070 D1/D2: a tunnel option shows the HTTPS redirect and the
    /// port rule, for this hostname only, before the address is attached,
    /// and says which token permissions they need. Direct options do not.
    #[test]
    fn a_tunnel_plan_shows_the_https_redirect_and_the_port_rule() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        let tunneled = &plan.options[0];
        assert_eq!(tunneled.kind, PlanOptionKind::ExistingTunnel);
        assert_eq!(
            tunneled.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                StepKind::RedirectToHttps,
                StepKind::StandardPortsOnly,
                StepKind::AttachDomain,
                StepKind::SetHttpPolicy,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]
        );
        // HTTPS only is the default, offered with the two ways off it.
        let field = tunneled
            .fields
            .iter()
            .find(|f| f.key == FIELD_HTTP_POLICY)
            .expect("the choice");
        assert!(!field.required);
        assert_eq!(field.placeholder.as_deref(), Some("https_only"));
        let FieldKind::Choice { choices } = &field.kind else {
            panic!("a choice field");
        };
        assert_eq!(
            choices.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            vec!["https_only", "allow_http", "allow_all"]
        );
        assert_eq!(choices[0].label, "HTTPS only (recommended)");
        assert!(!tunneled
            .warnings
            .iter()
            .any(|w| w.contains("unencrypted HTTP")));
        assert_eq!(
            tunneled.steps[0].label,
            "Redirect http://myapp.example.com to HTTPS, with a Cloudflare redirect rule for \
             this hostname only"
        );
        assert!(tunneled.steps[1]
            .label
            .starts_with("Refuse myapp.example.com on Cloudflare's other ports (8080, 8443"));
        assert!(tunneled.warnings.iter().any(|w| w
            .contains("the token needs Zone · Single Redirect · Edit")
            && w.contains("Zone · Zone WAF · Edit")
            && w.contains("still publishes")));
        let direct = &plan.options[1];
        assert_eq!(direct.kind, PlanOptionKind::DirectManagedDns);
        assert!(!direct.steps.iter().any(|s| matches!(
            s.kind,
            StepKind::RedirectToHttps | StepKind::StandardPortsOnly
        )));
    }

    /// ADR 070 D1: a new tunnel adds the rules once it exists, right
    /// before the address is attached.
    #[test]
    fn a_new_tunnel_plan_adds_the_rules_before_attaching() {
        let facts = PlanFacts {
            requested: Some("myapp.example.com".into()),
            tunnel_workers: vec![worker()],
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::NewTunnelWithToken]);
        let kinds: Vec<StepKind> = plan.options[0].steps.iter().map(|s| s.kind).collect();
        let at = kinds
            .iter()
            .position(|k| *k == StepKind::RedirectToHttps)
            .expect("redirect");
        assert_eq!(
            &kinds[at - 1..at + 3],
            &[
                StepKind::WaitForTunnel,
                StepKind::RedirectToHttps,
                StepKind::StandardPortsOnly,
                StepKind::AttachDomain
            ]
        );
        // The token help names the optional permissions.
        let token = plan.options[0]
            .fields
            .iter()
            .find(|f| f.key == FIELD_TOKEN)
            .expect("token field");
        assert!(token
            .help
            .as_deref()
            .is_some_and(|h| h.contains("Zone · Single Redirect · Edit")));
    }

    /// ADR 070 D1: no redirect for a hostname the free certificate does
    /// not cover; the port rule stays, and the plan says why.
    #[test]
    fn a_hostname_below_the_free_certificate_gets_no_redirect() {
        let facts = PlanFacts {
            requested: Some("myapp.lab.example.com".into()),
            tunnels: vec![tunnel("homelab", "lab.example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            ..base()
        };
        let plan = plan(&facts);
        let option = &plan.options[0];
        assert_eq!(option.kind, PlanOptionKind::ExistingTunnel);
        let kinds: Vec<StepKind> = option.steps.iter().map(|s| s.kind).collect();
        assert!(!kinds.contains(&StepKind::RedirectToHttps));
        assert_eq!(kinds[0], StepKind::StandardPortsOnly);
        assert!(option
            .warnings
            .iter()
            .any(|w| w.starts_with("HTTPS only is not offered for myapp.lab.example.com")));
        let (allowed, default) = http_policy_choices(&facts, "myapp.lab.example.com");
        assert_eq!(allowed, vec![HttpPolicy::AllowHttp, HttpPolicy::AllowAll]);
        assert_eq!(default, HttpPolicy::AllowHttp);
    }

    fn policy_steps(policy: HttpPolicy) -> Vec<StepKind> {
        let mut steps = vec![
            step(StepKind::AttachDomain, "attach"),
            step(StepKind::WaitForPublication, "wait"),
            step(StepKind::CheckReachability, "check"),
        ];
        place_http_policy_steps(&mut steps, "myapp.example.com", policy);
        steps.iter().map(|s| s.kind).collect()
    }

    /// ADR 070 D1: each choice runs only the rules it wants, and always
    /// records itself right after the address is attached.
    #[test]
    fn each_choice_runs_only_its_rules() {
        assert_eq!(
            policy_steps(HttpPolicy::HttpsOnly),
            vec![
                StepKind::RedirectToHttps,
                StepKind::StandardPortsOnly,
                StepKind::AttachDomain,
                StepKind::SetHttpPolicy,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]
        );
        assert_eq!(
            policy_steps(HttpPolicy::AllowHttp),
            vec![
                StepKind::StandardPortsOnly,
                StepKind::AttachDomain,
                StepKind::SetHttpPolicy,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]
        );
        assert_eq!(
            policy_steps(HttpPolicy::AllowAll),
            vec![
                StepKind::AttachDomain,
                StepKind::SetHttpPolicy,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]
        );
        // Placing again replaces, never duplicates.
        let mut steps = vec![step(StepKind::AttachDomain, "attach")];
        place_http_policy_steps(&mut steps, "myapp.example.com", HttpPolicy::HttpsOnly);
        place_http_policy_steps(&mut steps, "myapp.example.com", HttpPolicy::AllowAll);
        assert_eq!(
            steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![StepKind::AttachDomain, StepKind::SetHttpPolicy]
        );
    }

    /// Applying a choice puts the policy steps where the plan showed them:
    /// the rules ahead of the Access app, the record after the audience.
    #[test]
    fn placing_a_choice_keeps_the_access_app_and_audience_where_the_plan_put_them() {
        let mut steps = vec![
            step(StepKind::AccessApp, "app"),
            step(StepKind::AttachDomain, "attach"),
            step(StepKind::SetAudience, "gate"),
            step(StepKind::CheckReachability, "check"),
        ];
        place_http_policy_steps(&mut steps, "myapp.example.com", HttpPolicy::HttpsOnly);
        let expected = vec![
            StepKind::RedirectToHttps,
            StepKind::StandardPortsOnly,
            StepKind::AccessApp,
            StepKind::AttachDomain,
            StepKind::SetAudience,
            StepKind::SetHttpPolicy,
            StepKind::CheckReachability,
        ];
        assert_eq!(steps.iter().map(|s| s.kind).collect::<Vec<_>>(), expected);
        place_http_policy_steps(&mut steps, "myapp.example.com", HttpPolicy::HttpsOnly);
        assert_eq!(steps.iter().map(|s| s.kind).collect::<Vec<_>>(), expected);

        // Every option of a signed-in Access plan keeps its steps as shown
        // when its default choice is applied.
        let plan = plan(&access_facts(vec![provider(4, Ok(vec![]))]));
        assert!(!plan.options.is_empty());
        for option in &plan.options {
            let policy = chosen_http_policy(option, None)
                .expect("a valid default")
                .expect("a tunnel option offers the choice");
            let mut applied = option.steps.clone();
            place_http_policy_steps(&mut applied, "myapp.example.com", policy);
            assert_eq!(
                applied.iter().map(|s| s.kind).collect::<Vec<_>>(),
                option.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
                "{}",
                option.way_in
            );
        }
    }

    /// A zone Temps only guesses never takes HTTPS only away: the last two
    /// labels of `myapp.example.co.uk` are `co.uk`, not its zone.
    #[test]
    fn a_guessed_zone_does_not_refuse_https_only() {
        let (allowed, default) = http_policy_choices(&base(), "myapp.example.co.uk");
        assert_eq!(allowed, HttpPolicy::ALL.to_vec());
        assert_eq!(default, HttpPolicy::HttpsOnly);
        // A zone Temps knows still decides.
        let facts = PlanFacts {
            zones: vec![zone("example.co.uk", "cloudflare")],
            ..base()
        };
        let (allowed, _) = http_policy_choices(&facts, "myapp.lab.example.co.uk");
        assert!(!allowed.contains(&HttpPolicy::HttpsOnly));
        let (allowed, _) = http_policy_choices(&facts, "myapp.example.co.uk");
        assert!(allowed.contains(&HttpPolicy::HttpsOnly));
    }

    /// ADR 070 D1: a re-run offers the choice the address keeps, and the
    /// plan says plainly what it will also answer.
    #[test]
    fn a_re_run_keeps_the_recorded_choice_and_states_the_exposure() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            http_policies: [("myapp.example.com".to_string(), HttpPolicy::AllowAll)]
                .into_iter()
                .collect(),
            ..base()
        };
        let plan = plan(&facts);
        let option = &plan.options[0];
        assert_eq!(option.kind, PlanOptionKind::ExistingTunnel);
        let kinds: Vec<StepKind> = option.steps.iter().map(|s| s.kind).collect();
        assert!(!kinds.contains(&StepKind::RedirectToHttps));
        assert!(!kinds.contains(&StepKind::StandardPortsOnly));
        assert!(kinds.contains(&StepKind::SetHttpPolicy));
        let field = option
            .fields
            .iter()
            .find(|f| f.key == FIELD_HTTP_POLICY)
            .expect("the choice");
        assert_eq!(field.placeholder.as_deref(), Some("allow_all"));
        assert!(option.warnings.iter().any(|w| w.contains(
            "myapp.example.com will also answer over unencrypted HTTP (http://myapp.example.com) \
             and on Cloudflare's other ports"
        )));
        // No rule, so no word about the permissions rules need.
        assert!(!option
            .warnings
            .iter()
            .any(|w| w.contains("Zone · Zone WAF · Edit")));
    }

    /// ADR 070 D1: applying takes the answer, else the default shown;
    /// a value the option does not offer is refused.
    #[test]
    fn applying_takes_the_answer_or_the_default_shown() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            ..base()
        };
        let plan = plan(&facts);
        let tunneled = &plan.options[0];
        assert_eq!(
            chosen_http_policy(tunneled, None),
            Ok(Some(HttpPolicy::HttpsOnly))
        );
        assert_eq!(
            chosen_http_policy(tunneled, Some("allow_http")),
            Ok(Some(HttpPolicy::AllowHttp))
        );
        let refused = chosen_http_policy(tunneled, Some("sometimes")).expect_err("refused");
        assert!(
            refused.contains("`https_only`, `allow_http`, `allow_all`"),
            "{refused}"
        );
        // A direct way in offers no choice and creates no rule.
        let direct = &plan.options[1];
        assert_eq!(direct.kind, PlanOptionKind::DirectManagedDns);
        assert_eq!(chosen_http_policy(direct, Some("allow_all")), Ok(None));
    }

    /// ADR 068 D5's tunnel fix: the environment's own host under a tunnel
    /// is offered first as "every environment gets one", behind the
    /// public-names warning; the single-host option stays as the alternative.
    #[test]
    fn the_environment_host_under_a_tunnel_offers_environment_hosts_first() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            requested: Some("myapp-production.example.com".into()),
            environment_host_label: Some("myapp-production".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(
            kinds(&plan),
            vec![
                PlanOptionKind::TunnelEnvironmentHosts,
                PlanOptionKind::ExistingTunnel
            ]
        );
        let first = &plan.options[0];
        assert_eq!(first.way_in, "tunnel:homelab");
        assert_eq!(
            first.confirmation.as_deref(),
            Some(ENVIRONMENT_HOSTS_WARNING)
        );
        assert_eq!(
            first.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                StepKind::PublishEnvironmentHosts,
                StepKind::WaitForPublication,
                StepKind::CheckReachability
            ]
        );
        assert_eq!(
            permissions_for(PlanOptionKind::TunnelEnvironmentHosts),
            vec![Permission::SettingsWrite]
        );
    }

    /// A tunnel with a host suffix names the environment's host one level
    /// under its zone (`<label>-<suffix>.<zone>`), and offers environment
    /// hosts for that name, not for `<label>.<zone>`.
    #[test]
    fn a_tunnel_with_a_host_suffix_offers_the_suffixed_environment_host() {
        let lab = || TunnelFact {
            host_suffix: Some("lab".into()),
            ..tunnel("homelab", "example.com", "example.com")
        };
        let facts = |requested: &str| PlanFacts {
            tunnels: vec![lab()],
            requested: Some(requested.into()),
            environment_host_label: Some("myapp-production".into()),
            ..base()
        };
        let suffixed = facts("myapp-production-lab.example.com");
        assert_eq!(
            environment_hosts_tunnel(&suffixed, "myapp-production-lab.example.com")
                .map(|t| t.name.as_str()),
            Some("homelab")
        );
        assert!(kinds(&plan(&suffixed)).contains(&PlanOptionKind::TunnelEnvironmentHosts));
        // It names the pattern the tunnel uses, with the suffix.
        let planned = plan(&suffixed);
        let option = planned
            .options
            .iter()
            .find(|o| o.kind == PlanOptionKind::TunnelEnvironmentHosts)
            .expect("the environment hosts option");
        assert!(
            option
                .description
                .contains("publishes each environment as <environment>-lab.example.com,"),
            "{}",
            option.description
        );
        // The unsuffixed name is not this tunnel's environment host.
        let plain = facts("myapp-production.example.com");
        assert!(environment_hosts_tunnel(&plain, "myapp-production.example.com").is_none());
        assert!(!kinds(&plan(&plain)).contains(&PlanOptionKind::TunnelEnvironmentHosts));
    }

    #[test]
    fn environment_hosts_are_not_offered_when_they_cannot_apply() {
        let with = |facts: PlanFacts| {
            kinds(&plan(&PlanFacts {
                requested: Some("myapp-production.example.com".into()),
                environment_host_label: Some("myapp-production".into()),
                ..facts
            }))
        };
        let homelab = || tunnel("homelab", "example.com", "example.com");
        // Another address than the environment's own host.
        assert!(!kinds(&plan(&PlanFacts {
            tunnels: vec![homelab()],
            requested: Some("shop.example.com".into()),
            environment_host_label: Some("myapp-production".into()),
            ..base()
        }))
        .contains(&PlanOptionKind::TunnelEnvironmentHosts));
        // Some tunnel already has them on (Q3: at most one).
        assert!(!with(PlanFacts {
            tunnels: vec![
                homelab(),
                TunnelFact {
                    id: 4,
                    environment_hosts: true,
                    ..tunnel("edge", "other.example.net", "example.net")
                },
            ],
            ..base()
        })
        .contains(&PlanOptionKind::TunnelEnvironmentHosts));
        // An address that is private or for signed-in people (Security).
        assert!(!with(PlanFacts {
            tunnels: vec![homelab()],
            audiences: vec![("myapp.internal.example.com".into(), Audience::Private)],
            ..base()
        })
        .contains(&PlanOptionKind::TunnelEnvironmentHosts));
        // A plan to make the address signed-in (ADR 065): environment hosts
        // are public.
        assert!(!with(PlanFacts {
            tunnels: vec![homelab()],
            audience: Audience::SignedIn,
            ..base()
        })
        .contains(&PlanOptionKind::TunnelEnvironmentHosts));
        // Served by the control plane: no tunnel carries it.
        assert!(!with(PlanFacts {
            tunnels: vec![homelab()],
            served_by_workers: false,
            ..base()
        })
        .contains(&PlanOptionKind::TunnelEnvironmentHosts));
    }

    #[test]
    fn a_tunnel_that_publishes_only_chosen_hostnames_gets_a_choice() {
        let facts = PlanFacts {
            tunnels: vec![TunnelFact {
                auto_publish: false,
                ..tunnel("homelab", "example.com", "example.com")
            }],
            requested: Some("Shop.Example.com.".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(plan.address.as_deref(), Some("shop.example.com"));
        assert!(plan.options[0]
            .steps
            .iter()
            .any(|s| s.kind == StepKind::RouteHostname));
        // The address was given, so it is not asked again; only what it
        // answers is (ADR 070).
        assert!(plan.options[0]
            .fields
            .iter()
            .all(|f| f.key == FIELD_HTTP_POLICY));
        // No choice exists for it yet, so recording one changes nobody's:
        // one click applies it, without a confirmation.
        assert_eq!(plan.options[0].confirmation, None);
        assert!(plan.options[0].recommended);
    }

    #[test]
    fn a_cloudflare_account_without_a_tunnel_offers_a_new_tunnel_on_a_worker() {
        let facts = PlanFacts {
            zones: vec![zone("example.com", "cloudflare")],
            cloudflare_accounts: vec![NamedId {
                id: 3,
                name: "cf".into(),
            }],
            tunnel_workers: vec![worker()],
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::NewTunnel]);
        let option = &plan.options[0];
        assert_eq!(option.actions, 2);
        assert_eq!(option.title, "Create a tunnel on master");
        // One account: nothing to choose.
        assert!(option.fields.iter().all(|f| f.key != FIELD_DNS_PROVIDER));
    }

    #[test]
    fn nothing_but_a_worker_asks_for_a_token() {
        let facts = PlanFacts {
            tunnel_workers: vec![worker()],
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::NewTunnelWithToken]);
        let option = &plan.options[0];
        assert_eq!(option.actions, 3);
        assert_eq!(option.fields.len(), 2);
        assert_eq!(option.fields[0].key, FIELD_TOKEN);
        assert_eq!(option.fields[1].key, FIELD_HTTP_POLICY);
        assert!(matches!(option.fields[0].kind, FieldKind::Secret));
        assert_eq!(option.steps[0].kind, StepKind::CheckToken);
    }

    #[test]
    fn http_01_is_only_offered_when_a_direct_ingress_takes_port_80() {
        let facts = PlanFacts {
            directs: vec![direct(false)],
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert!(blocked.reason.contains("port 80"), "{}", blocked.reason);

        let facts = PlanFacts {
            directs: vec![direct(true)],
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        assert_eq!(
            kinds(&plan_of(&facts)),
            vec![PlanOptionKind::DirectManualDns]
        );
    }

    fn plan_of(facts: &PlanFacts) -> ReachabilityPlan {
        plan(facts)
    }

    #[test]
    fn direct_with_managed_dns_comes_before_a_new_tunnel_and_manual_dns_after() {
        let facts = PlanFacts {
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            cloudflare_accounts: vec![NamedId {
                id: 3,
                name: "cf".into(),
            }],
            tunnel_workers: vec![worker()],
            ..base()
        };
        assert_eq!(
            kinds(&plan(&facts)),
            vec![PlanOptionKind::DirectManagedDns, PlanOptionKind::NewTunnel]
        );

        let facts = PlanFacts {
            directs: vec![direct(true)],
            tunnel_workers: vec![worker()],
            requested: Some("myapp.example.org".into()),
            ..base()
        };
        assert_eq!(
            kinds(&plan(&facts)),
            vec![
                PlanOptionKind::NewTunnelWithToken,
                PlanOptionKind::DirectManualDns
            ]
        );
    }

    #[test]
    fn an_environment_on_the_control_plane_gets_no_tunnel() {
        let facts = PlanFacts {
            tunnel_workers: vec![worker()],
            served_by_workers: false,
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert!(plan.options.is_empty());
        assert!(plan
            .blocked
            .expect("blocked")
            .reason
            .contains("runs on the control plane"));
    }

    fn control_plane_host(host: &str, ips: &[&str]) -> ControlPlaneHost {
        ControlPlaneHost {
            host: host.into(),
            ips: ips.iter().map(|ip| ip.parse().expect("ip")).collect(),
        }
    }

    /// A console reached over a tailnet: the control plane's only host
    /// resolves to a CGNAT address, so nothing can serve an environment
    /// that runs there, and the plan says why and where to fix it.
    #[test]
    fn a_control_plane_without_a_public_address_says_what_its_host_resolves_to() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            served_by_workers: false,
            control_plane_hosts: Some(vec![control_plane_host(
                "console.example.ts.net",
                &["100.101.102.103"],
            )]),
            ..base()
        };
        let plan = plan(&facts);
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert!(
            blocked.reason.starts_with(
                "production runs on the control plane, which has no public address to point \
                 DNS at: it has no edge target address, the server could not detect its own \
                 public address, and console.example.ts.net resolves to 100.101.102.103, a \
                 carrier-grade NAT address, such as Tailscale's."
            ),
            "{}",
            blocked.reason
        );
        assert!(
            blocked.reason.contains("deploy production to a worker"),
            "{}",
            blocked.reason
        );
        let action = blocked.action.expect("action");
        assert_eq!(action.href.as_deref(), Some(EDGE_TARGET_SETTINGS_PATH));
    }

    #[test]
    fn a_control_plane_address_names_each_host_and_why_it_is_not_public() {
        let facts = PlanFacts {
            served_by_workers: false,
            control_plane_hosts: Some(vec![
                control_plane_host("10.0.0.5", &["10.0.0.5"]),
                control_plane_host("console.example.com", &[]),
            ]),
            ..base()
        };
        let reason = plan(&facts).blocked.expect("blocked").reason;
        assert!(
            reason.contains(
                "10.0.0.5 is a private network address; console.example.com does not resolve."
            ),
            "{reason}"
        );
    }

    #[test]
    fn a_control_plane_with_no_host_to_look_up_says_so() {
        let facts = PlanFacts {
            served_by_workers: false,
            control_plane_hosts: Some(Vec::new()),
            ..base()
        };
        let reason = plan(&facts).blocked.expect("blocked").reason;
        assert!(
            reason.contains(
                "it has no edge target, and the server could not detect its own public address."
            ),
            "{reason}"
        );
    }

    /// A reported install: the console sits behind Cloudflare's proxy, so
    /// its hostname resolves to Cloudflare's edge. That is said for what it
    /// is, never taken as the server's address.
    #[test]
    fn a_console_behind_cloudflare_is_described_as_cloudflares_edge() {
        let facts = PlanFacts {
            served_by_workers: false,
            control_plane_hosts: Some(vec![control_plane_host(
                "console.example.com",
                &["104.16.0.1"],
            )]),
            ..base()
        };
        let reason = plan(&facts).blocked.expect("blocked").reason;
        assert!(reason.contains("104.16.0.1, Cloudflare's edge"), "{reason}");
        assert!(!reason.contains("104.16.0.1, a public address"), "{reason}");
    }

    /// The server's own origin refused (a Cloudflare edge target) is the
    /// reason given, in place of the hostnames' resolution.
    #[test]
    fn a_refused_origin_is_the_reason_the_control_plane_is_unaddressed() {
        let facts = PlanFacts {
            served_by_workers: false,
            control_plane_hosts: Some(vec![control_plane_host(
                "console.example.com",
                &["104.16.0.1"],
            )]),
            control_plane_refusal: Some(
                "the edge target is 104.16.0.1, which belongs to Cloudflare's edge".into(),
            ),
            ..base()
        };
        let blocked = plan(&facts).blocked.expect("blocked");
        assert!(
            blocked.reason.contains(
                "DNS at: the edge target is 104.16.0.1, which belongs to Cloudflare's edge"
            ),
            "{}",
            blocked.reason
        );
        assert_eq!(
            blocked.action.and_then(|a| a.href).as_deref(),
            Some(EDGE_TARGET_SETTINGS_PATH)
        );
    }

    /// A managed zone issues over DNS-01, so a direct ingress that does not
    /// answer on port 80 (a firewall, a proxy in front) is still offered,
    /// and its steps say so.
    #[test]
    fn a_managed_zone_offers_the_direct_way_in_over_dns01_without_port_80() {
        let facts = PlanFacts {
            directs: vec![direct(false)],
            zones: vec![zone("example.com", "cloudflare")],
            requested: Some("myapp.example.com".into()),
            dns_records: vec![(
                "myapp.example.com".into(),
                "A".into(),
                PlannedRecord::Absent,
            )],
            ..base()
        };
        let planned = plan(&facts);
        let option = planned
            .options
            .iter()
            .find(|o| o.kind == PlanOptionKind::DirectManagedDns)
            .expect("direct option over DNS-01");
        let certificate = option
            .steps
            .iter()
            .find(|s| s.kind == StepKind::IssueCertificate)
            .expect("certificate step");
        assert!(
            certificate.label.contains("over DNS-01 through cf"),
            "{}",
            certificate.label
        );
        assert_eq!(
            direct_for(&facts, PlanOptionKind::DirectManagedDns).map(|d| d.name.as_str()),
            Some("edge-1")
        );
        assert!(direct_for(&facts, PlanOptionKind::DirectManualDns).is_none());
    }

    /// The record the DNS-01 option would write is read even when no
    /// direct ingress takes port 80, so an existing record there keeps its
    /// state (and an unmanaged one its refusal) in the plan and fingerprint.
    #[test]
    fn the_record_a_dns01_direct_option_writes_is_read_without_port_80() {
        let facts_with = |record: PlannedRecord| PlanFacts {
            directs: vec![direct(false)],
            dns_records: vec![("myapp.example.com".into(), "A".into(), record)],
            ..direct_facts(PlannedRecord::Absent)
        };
        // The key the service reads is the one the DNS-01 option writes.
        assert_eq!(
            records_to_read(&facts_with(PlannedRecord::Absent), "myapp.example.com"),
            vec![("myapp.example.com".to_string(), "A".to_string())]
        );

        // A record Temps does not manage there is never offered for change.
        let unmanaged = plan_of(&facts_with(seen("198.51.100.1", "t", false)));
        assert!(!kinds(&unmanaged).contains(&PlanOptionKind::DirectManagedDns));
        let blocked = format!("{:?}", unmanaged.blocked);
        assert!(blocked.contains("that Temps did not create"), "{blocked}");

        // A managed one keeps its state in the plan and the fingerprint.
        let managed = facts_with(seen("198.51.100.1", "t", true));
        let planned = plan(&managed);
        let dns = planned.options[0]
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetDnsRecord)
            .expect("dns step");
        assert!(dns.label.contains("from 198.51.100.1"), "{}", dns.label);
        let host = Some("myapp.example.com");
        assert_ne!(
            fingerprint(&managed, host),
            fingerprint(&facts_with(PlannedRecord::Absent), host)
        );
    }

    /// ADR 031: a DNS-only record in a Cloudflare zone bypasses Cloudflare
    /// and an origin lock behind it. The step says how the record is
    /// served, and the plan warns while the zone does not proxy.
    #[test]
    fn a_dns_only_record_in_a_cloudflare_zone_is_warned_about() {
        let dns_only = PlanFacts {
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            requested: Some("myapp.example.com".into()),
            dns_records: vec![(
                "myapp.example.com".into(),
                "A".into(),
                PlannedRecord::Absent,
            )],
            ..base()
        };
        let option = |facts: &PlanFacts| {
            plan(facts)
                .options
                .into_iter()
                .find(|o| o.kind == PlanOptionKind::DirectManagedDns)
                .expect("direct option")
        };
        let warned = option(&dns_only);
        let record = warned
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetDnsRecord)
            .expect("record step");
        assert!(record.label.contains("DNS only"), "{}", record.label);
        assert!(
            warned
                .warnings
                .iter()
                .any(|w| w.contains("origin lock") && w.contains("Proxy through Cloudflare")),
            "{:?}",
            warned.warnings
        );

        let mut proxied_zone = zone("example.com", "cloudflare");
        proxied_zone.proxied_by_default = true;
        let proxied = option(&PlanFacts {
            zones: vec![proxied_zone],
            ..dns_only.clone()
        });
        let record = proxied
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetDnsRecord)
            .expect("record step");
        assert!(record.label.contains("proxied by cf"), "{}", record.label);
        assert!(
            !proxied.warnings.iter().any(|w| w.contains("origin lock")),
            "{:?}",
            proxied.warnings
        );

        // A provider that cannot proxy has nothing to warn about.
        let plain = option(&PlanFacts {
            zones: vec![zone("example.com", "route53")],
            ..dns_only
        });
        assert!(!plain.warnings.iter().any(|w| w.contains("origin lock")));
    }

    /// A known proxy's edge is never a direct ingress's address.
    #[test]
    fn a_direct_ingress_at_a_cloudflare_address_is_not_offered_over_dns01() {
        let mut at_cloudflare = direct(true);
        at_cloudflare.ips = vec!["104.16.0.1".parse().expect("ip")];
        let facts = PlanFacts {
            directs: vec![at_cloudflare],
            ..base()
        };
        assert!(dns01_direct(&facts).is_none());
    }

    /// The fact also reaches the choice the user is offered first.
    #[test]
    fn a_choice_on_an_unaddressed_control_plane_carries_the_same_reason() {
        let facts = PlanFacts {
            served_by_workers: false,
            control_plane_hosts: Some(vec![control_plane_host(
                "console.example.ts.net",
                &["100.101.102.103"],
            )]),
            ..base()
        };
        let choice = choice(&facts);
        assert!(!choice.available);
        assert_eq!(
            choice.blocked.expect("blocked").reason,
            plan(&facts).blocked.expect("blocked").reason
        );
    }

    #[test]
    fn no_willing_worker_names_the_command_that_fixes_it() {
        let facts = PlanFacts {
            workers_refusing: vec!["edge-1".into()],
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        let blocked = plan(&facts).blocked.expect("blocked");
        assert!(blocked.reason.contains("edge-1"));
        assert_eq!(
            blocked.action.and_then(|a| a.command).as_deref(),
            Some("temps agent ingress delegated")
        );
    }

    #[test]
    fn unusable_addresses_and_audiences_are_refused_with_the_reason() {
        let local = plan(&PlanFacts {
            requested: Some("app.localho.st".into()),
            ..base()
        });
        assert!(local.address_error.is_some());
        let taken = plan(&PlanFacts {
            requested: Some("myapp.example.com".into()),
            taken_elsewhere: ["myapp.example.com".to_string()].into_iter().collect(),
            ..base()
        });
        assert!(taken
            .address_error
            .expect("taken")
            .contains("another environment"));
        let private = plan(&PlanFacts {
            audience: Audience::Private,
            ..base()
        });
        assert!(private.options.is_empty());
        assert!(private.blocked.is_some());
    }

    #[test]
    fn tunnel_domains_and_names() {
        assert_eq!(
            tunnel_domain_for("app.example.com", "example.com"),
            "example.com"
        );
        assert_eq!(
            tunnel_domain_for("app.lab.example.com", "example.com"),
            "lab.example.com"
        );
        assert_eq!(guess_zone("app.lab.example.com"), "example.com");
        assert_eq!(unique_tunnel_name("example.com", &[]), "example-com");
        assert_eq!(
            unique_tunnel_name("example.com", &["example-com".into()]),
            "example-com-2"
        );
        let decoded_keys = |url: String| {
            assert!(url.contains("accountId=*&zoneId=all&name=Temps"));
            url.split_once("permissionGroupKeys=")
                .and_then(|(_, rest)| rest.split_once('&'))
                .map(|(keys, _)| keys)
                .expect("keys")
                .replace("%5B", "[")
                .replace("%5D", "]")
                .replace("%7B", "{")
                .replace("%7D", "}")
                .replace("%22", "\"")
                .replace("%3A", ":")
                .replace("%2C", ",")
        };
        assert_eq!(
            decoded_keys(cloudflare_token_url()),
            r#"[{"key":"zone","type":"read"},{"key":"dns","type":"edit"},{"key":"argotunnel","type":"edit"}]"#
        );
        assert_eq!(
            decoded_keys(cloudflare_dns_token_url()),
            r#"[{"key":"zone","type":"read"},{"key":"dns","type":"edit"}]"#
        );
    }

    #[test]
    fn several_cloudflare_accounts_ask_which_one() {
        let facts = PlanFacts {
            cloudflare_accounts: vec![
                NamedId {
                    id: 3,
                    name: "a".into(),
                },
                NamedId {
                    id: 4,
                    name: "b".into(),
                },
            ],
            tunnel_workers: vec![worker()],
            requested: Some("myapp.example.net".into()),
            ..base()
        };
        let plan = plan(&facts);
        assert!(plan.options[0]
            .fields
            .iter()
            .any(|f| f.key == FIELD_DNS_PROVIDER));
    }

    #[test]
    fn a_hostname_kept_off_tunnels_is_only_routed_after_confirmation() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            choices: vec![("shop.example.com".into(), None)],
            requested: Some("shop.example.com".into()),
            ..base()
        };
        let plan = plan(&facts);
        let option = &plan.options[0];
        assert_eq!(option.kind, PlanOptionKind::ExistingTunnel);
        assert_eq!(option.actions, 2);
        assert!(option
            .steps
            .iter()
            .any(|s| s.kind == StepKind::RouteHostname));
        let confirmation = option.confirmation.as_deref().expect("confirmation");
        assert!(confirmation.contains("set to no tunnel"), "{confirmation}");
    }

    #[test]
    fn a_hostname_published_automatically_needs_no_choice_or_confirmation() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            requested: Some("shop.example.com".into()),
            ..base()
        };
        let option = &plan(&facts).options[0];
        assert_eq!(option.confirmation, None);
        assert!(!option
            .steps
            .iter()
            .any(|s| s.kind == StepKind::RouteHostname));
    }

    #[test]
    fn the_service_intent_wins_over_the_local_selection() {
        let mut other = tunnel("other", "example.com", "example.com");
        other.id = 2;
        other.ready = false;
        let mut intents = HashMap::new();
        intents.insert(
            "shop.example.com".to_string(),
            PublicationIntent::Tunnel {
                connector_id: 2,
                by_choice: true,
            },
        );
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com"), other],
            intents,
            requested: Some("shop.example.com".into()),
            ..base()
        };
        let option = &plan(&facts).options[0];
        assert_eq!(option.way_in, "tunnel:homelab");
        let confirmation = option.confirmation.as_deref().expect("confirmation");
        assert!(
            confirmation.contains("set to tunnel `other` now, which is not ready"),
            "{confirmation}"
        );
    }

    #[test]
    fn a_private_allow_list_blocks_every_tunnel_option_naming_the_rule() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            tunnel_workers: vec![worker()],
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            private_rule: Some(PrivateAllowList {
                rule: "the IP access allow list of environment `production`".into(),
                cidr: "100.64.0.0/10".into(),
            }),
            requested: Some("shop.example.com".into()),
            ..base()
        };
        let planned = plan(&facts);
        assert_eq!(kinds(&planned), vec![PlanOptionKind::DirectManagedDns]);
        let note = planned.options[0].warnings.last().expect("why no tunnel");
        assert!(
            note.contains("tunnel `homelab`")
                && note.contains("100.64.0.0/10")
                && note.contains("environment `production`"),
            "{note}"
        );
        // With no direct ingress either, it is why nothing is offered.
        let planned = plan(&PlanFacts {
            directs: Vec::new(),
            ..facts
        });
        assert!(planned.options.is_empty());
        let blocked = planned.blocked.expect("blocked");
        assert!(
            blocked.reason.contains("100.64.0.0/10"),
            "{}",
            blocked.reason
        );
    }

    #[test]
    fn the_fingerprint_follows_what_the_plan_depends_on() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            ..base()
        };
        let a = fingerprint(&facts, Some("shop.example.com"));
        assert_eq!(a.len(), 64);
        assert_eq!(a, fingerprint(&facts.clone(), Some("shop.example.com")));
        assert_ne!(a, fingerprint(&facts, Some("blog.example.com")));
        let mut changed = facts.clone();
        changed.tunnels[0].auto_publish = false;
        assert_ne!(a, fingerprint(&changed, Some("shop.example.com")));
        let mut chosen = facts.clone();
        chosen.choices.push(("shop.example.com".into(), None));
        assert_ne!(a, fingerprint(&chosen, Some("shop.example.com")));
        let mut moved = facts.clone();
        moved.worker_modes.push((2, Some("behind_proxy".into())));
        assert_ne!(a, fingerprint(&moved, Some("shop.example.com")));
        let mut audiences = facts.clone();
        audiences
            .audiences
            .push(("shop.example.com".into(), Audience::Public));
        assert_ne!(a, fingerprint(&audiences, Some("shop.example.com")));
        // Order does not matter.
        let mut two = facts.clone();
        let mut second = tunnel("b", "example.net", "example.net");
        second.id = 2;
        two.tunnels.push(second);
        let mut reversed = two.clone();
        reversed.tunnels.reverse();
        assert_eq!(
            fingerprint(&two, Some("shop.example.com")),
            fingerprint(&reversed, Some("shop.example.com"))
        );
    }

    /// A listener that broadens who it admits after planning (10.8.0.0/24 to
    /// 10.0.0.0/8, same address) must not let `apply` store the broader
    /// range the operator never saw: the admitted ranges are fingerprinted.
    #[test]
    fn a_listener_admitting_other_ranges_changes_the_fingerprint() {
        let host = Some("myapp.example.com");
        let narrow = PlanFacts {
            private_workers: vec![PrivateWorkerFact {
                admit: Some("10.8.0.0/24".into()),
                ..private_worker_fact(None)
            }],
            ..base()
        };
        let mut broad = narrow.clone();
        broad.private_workers[0].admit = Some("10.0.0.0/8".into());
        assert_ne!(fingerprint(&narrow, host), fingerprint(&broad, host));
        assert_eq!(
            fingerprint(&narrow, host),
            fingerprint(&narrow.clone(), host)
        );
    }

    fn seen(content: &str, modified: &str, managed: bool) -> PlannedRecord {
        PlannedRecord::Present {
            record: crate::reachability::model::DnsRecordState {
                provider_id: 3,
                label: "myapp".into(),
                record_id: Some("rec-1".into()),
                record_type: "A".into(),
                content: content.into(),
                modified_on: Some(modified.into()),
                managed,
                run_id: None,
                proxied: Some(false),
                proxy_toggled_run_id: None,
            },
        }
    }

    fn direct_facts(record: PlannedRecord) -> PlanFacts {
        PlanFacts {
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            requested: Some("myapp.example.com".into()),
            dns_records: vec![("myapp.example.com".into(), "A".into(), record)],
            ..base()
        }
    }

    /// ADR 064 D4: a DNS record edited after planning makes `apply` refuse
    /// the plan (409 with a new one), because the record is in the
    /// fingerprint: its content, and its modification time even when the
    /// content is the same again.
    #[test]
    fn a_dns_record_edited_after_planning_changes_the_fingerprint() {
        let host = Some("myapp.example.com");
        let planned = direct_facts(seen("198.51.100.1", "2026-10-24T10:00:00Z", true));
        let print = fingerprint(&planned, host);
        assert_eq!(print, fingerprint(&planned.clone(), host));
        let edited = direct_facts(seen("198.51.100.2", "2026-10-24T10:05:00Z", true));
        assert_ne!(print, fingerprint(&edited, host));
        let touched = direct_facts(seen("198.51.100.1", "2026-10-24T10:06:00Z", true));
        assert_ne!(print, fingerprint(&touched, host));
        let removed = direct_facts(PlannedRecord::Absent);
        assert_ne!(print, fingerprint(&removed, host));
        // Only the record a plan would write is read for it.
        assert_eq!(
            records_to_read(&planned, "myapp.example.com"),
            vec![("myapp.example.com".to_string(), "A".to_string())]
        );
    }

    #[test]
    fn a_plan_shows_the_record_it_would_change_and_never_takes_over_one() {
        let plan = plan(&direct_facts(seen("198.51.100.1", "t", true)));
        let option = &plan.options[0];
        assert_eq!(option.kind, PlanOptionKind::DirectManagedDns);
        let dns = option
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetDnsRecord)
            .expect("dns step");
        assert!(
            dns.label.contains("from 198.51.100.1 to 203.0.113.5"),
            "{}",
            dns.label
        );
        assert!(
            option
                .warnings
                .iter()
                .any(|w| w.contains("Undo puts 198.51.100.1 back")),
            "{:?}",
            option.warnings
        );

        // A record Temps does not manage is never offered for change.
        let plan = plan_of(&direct_facts(seen("198.51.100.1", "t", false)));
        assert!(!kinds(&plan).contains(&PlanOptionKind::DirectManagedDns));
        let blocked = format!("{:?}", plan.blocked);
        assert!(blocked.contains("that Temps did not create"), "{blocked}");
    }

    fn private_worker_fact(error: Option<&str>) -> PrivateWorkerFact {
        PrivateWorkerFact {
            id: 2,
            name: "homelab".into(),
            listener: Some("100.101.102.103".parse().expect("ip")),
            tailscale: true,
            error: error.map(str::to_string),
            admit: None,
        }
    }

    fn private_facts() -> PlanFacts {
        PlanFacts {
            audience: Audience::Private,
            requested: Some("internal.example.com".into()),
            zones: vec![zone("example.com", "cloudflare")],
            private_workers: vec![private_worker_fact(None)],
            suggested_private_worker: Some("homelab".into()),
            // A tunnel and a direct ingress are never what a private
            // address goes through.
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            directs: vec![direct(true)],
            ..base()
        }
    }

    /// ADR 064 D5: without a worker in private mode the plan names the
    /// command and the worker; Temps never turns it on itself.
    #[test]
    fn a_private_plan_without_a_private_worker_names_the_command_and_worker() {
        let facts = PlanFacts {
            private_workers: Vec::new(),
            ..private_facts()
        };
        let plan = plan(&facts);
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert!(blocked.reason.contains("homelab"), "{}", blocked.reason);
        let action = blocked.action.expect("action");
        assert_eq!(action.kind, ActionKind::RunCommand);
        assert_eq!(action.command.as_deref(), Some(PRIVATE_COMMAND));
        assert!(action.label.contains("homelab"));

        let failing = plan_of(&PlanFacts {
            private_workers: vec![private_worker_fact(Some("tailscale0 has no address"))],
            ..private_facts()
        });
        assert!(failing.options.is_empty());
        assert!(failing
            .blocked
            .expect("blocked")
            .reason
            .contains("tailscale0 has no address"));
    }

    #[test]
    fn a_private_plan_points_at_the_listener_and_issues_over_dns_01() {
        let facts = private_facts();
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::PrivateWorker]);
        let option = &plan.options[0];
        assert_eq!(option.way_in, "private:homelab");
        assert_eq!(
            option.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::SetDnsRecord,
                StepKind::IssueCertificate,
                StepKind::CheckReachability
            ]
        );
        assert!(option.steps[2].label.contains("100.101.102.103"));
        assert!(option.steps[3].label.contains("DNS-01"));
        assert!(option.steps[1].label.contains("100.64.0.0/10"));
        assert!(option.description.contains("Tailscale"));
        // The console shows this before Create.
        assert!(
            option.warnings[0].contains("public DNS record")
                && option.warnings[0].contains("100.101.102.103"),
            "{:?}",
            option.warnings
        );
        assert_eq!(
            records_to_read(&facts, "internal.example.com"),
            vec![("internal.example.com".to_string(), "A".to_string())]
        );

        // DNS-01 and the record need a zone Temps manages.
        let unmanaged = plan_of(&PlanFacts {
            requested: Some("internal.example.org".into()),
            ..private_facts()
        });
        assert!(unmanaged.options.is_empty());
        assert!(unmanaged
            .blocked
            .expect("blocked")
            .reason
            .contains("DNS-01"));

        // A record Temps does not manage is never taken over.
        let mut taken = private_facts();
        taken.dns_records = vec![(
            "internal.example.com".into(),
            "A".into(),
            seen("10.0.0.9", "2026-10-01", false),
        )];
        assert!(plan_of(&taken).options.is_empty());

        // Where the environment runs on the control plane and the operator
        // has not let it serve privately (ADR-115 D2), the plan asks for that
        // consent, in one click or one command.
        let on_cp = plan_of(&PlanFacts {
            served_by_workers: false,
            private_workers: Vec::new(),
            ..private_facts()
        });
        assert!(on_cp.options.is_empty());
        let blocked = on_cp.blocked.expect("blocked");
        assert!(
            blocked.reason.contains("runs on this machine"),
            "{}",
            blocked.reason
        );
        let action = blocked.action.expect("action");
        assert_eq!(action.kind, ActionKind::ServePrivately);
        assert_eq!(
            action.command.as_deref(),
            Some(crate::reachability::service::CONTROL_PLANE_PRIVATE_COMMAND)
        );

        // The fingerprint follows the listener.
        let mut moved = private_facts();
        moved.private_workers[0].listener = Some("100.101.102.104".parse().expect("ip"));
        assert_ne!(
            fingerprint(&facts, Some("internal.example.com")),
            fingerprint(&moved, Some("internal.example.com"))
        );
    }

    fn control_plane_fact(error: Option<&str>) -> PrivateWorkerFact {
        PrivateWorkerFact {
            id: temps_core::CONTROL_PLANE_NODE_ID,
            name: "this machine".into(),
            listener: error
                .is_none()
                .then(|| "100.101.102.103".parse().expect("ip")),
            tailscale: error.is_none(),
            error: error.map(str::to_string),
            admit: error
                .is_none()
                .then(|| "100.64.0.0/10,fd7a:115c:a1e0::/48".to_string()),
        }
    }

    /// ADR-115 D5: the console's own host is never planned as an app's.
    #[test]
    fn the_console_host_is_never_an_apps_address() {
        for audience in [Audience::Private, Audience::Public] {
            let plan = plan_of(&PlanFacts {
                audience,
                requested: Some("Temps.Example.com".into()),
                platform_hosts: vec!["temps.example.com".into()],
                ..private_facts()
            });
            assert!(plan.options.is_empty(), "{audience:?}");
            assert!(
                plan.address_error
                    .as_deref()
                    .is_some_and(|e| e.contains("console's own address")),
                "{audience:?}: {:?}",
                plan.address_error
            );
        }
    }

    /// ADR-115 D6: an environment placed on workers that none serves yet is
    /// still a worker's to serve, never this machine's.
    #[test]
    fn a_worker_placed_environment_is_never_planned_on_this_machine() {
        let facts = PlanFacts {
            served_by_workers: false,
            on_workers: true,
            ..private_facts()
        };
        assert!(!runs_on_control_plane(&facts));
        let plan = plan_of(&facts);
        assert!(plan.blocked.is_none(), "{:?}", plan.blocked);
        assert_eq!(plan.options[0].way_in, "private:homelab");

        // Without a private worker the plan asks for one, not for this
        // machine to serve privately.
        let none = plan_of(&PlanFacts {
            private_workers: Vec::new(),
            ..facts
        });
        let blocked = none.blocked.expect("blocked");
        assert!(
            !blocked.reason.contains("runs on this machine"),
            "{}",
            blocked.reason
        );
        assert!(blocked
            .action
            .as_ref()
            .is_none_or(|a| a.kind != ActionKind::ServePrivately));
    }

    /// ADR-115 D6: an environment on the control plane is served privately
    /// by this machine, through the same DNS-01 plan as a worker's.
    #[test]
    fn the_control_plane_serves_privately_what_it_runs() {
        let facts = PlanFacts {
            served_by_workers: false,
            private_workers: vec![control_plane_fact(None)],
            ..private_facts()
        };
        let plan = plan_of(&facts);
        assert!(plan.blocked.is_none(), "{:?}", plan.blocked);
        let option = &plan.options[0];
        assert_eq!(option.kind, PlanOptionKind::PrivateWorker);
        assert_eq!(option.way_in, "private:this machine");
        assert!(
            option.title.contains("through this machine"),
            "{}",
            option.title
        );
        assert!(option.description.contains("100.101.102.103"));
        assert!(
            !option.description.contains("worker"),
            "{}",
            option.description
        );

        // Allowed, but the proxy does not cover the address: the plan says
        // why, without a worker command.
        let refused = plan_of(&PlanFacts {
            private_workers: vec![control_plane_fact(Some(
                "The proxy listens on 203.0.113.7:443 only.",
            ))],
            ..facts.clone()
        });
        assert!(refused.options.is_empty());
        let blocked = refused.blocked.expect("blocked");
        assert!(
            blocked.reason.contains("203.0.113.7:443"),
            "{}",
            blocked.reason
        );
        assert!(blocked.action.is_none());

        // ADR-115 D7: chosen tailnet users are not served from here yet.
        let users = plan_of(&PlanFacts {
            audience: Audience::TailnetUsers,
            principals: vec![
                temps_core::tailnet::TailnetPrincipal::parse("alice@example.com").expect("a login"),
            ],
            ..facts
        });
        assert!(users.options.is_empty());
        let blocked = users.blocked.expect("blocked");
        assert!(
            blocked
                .reason
                .contains("cannot yet limit one to chosen people"),
            "{}",
            blocked.reason
        );
    }

    /// ADR 064 Security: making a private address public says what becomes
    /// public, as a step undo can reverse.
    #[test]
    fn a_public_plan_for_a_private_address_says_it_becomes_public() {
        let facts = PlanFacts {
            requested: Some("internal.example.com".into()),
            attached_here: vec!["internal.example.com".into()],
            audiences: vec![("internal.example.com".into(), Audience::Private)],
            private_ranges: vec![("internal.example.com".into(), Some("100.64.0.0/10".into()))],
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            ..base()
        };
        let plan = plan(&facts);
        assert!(!plan.options.is_empty());
        for option in &plan.options {
            assert!(
                option.steps.iter().any(|s| s.kind == StepKind::SetAudience),
                "{:?}",
                option.steps
            );
            assert!(option.warnings[0].contains("anyone on the internet can open"));
            assert!(option.warnings[0].contains("private to 100.64.0.0/10"));
        }
        // A public address gets no such step.
        let public = plan_of(&PlanFacts {
            audiences: vec![("internal.example.com".into(), Audience::Public)],
            ..facts
        });
        assert!(public
            .options
            .iter()
            .all(|o| o.steps.iter().all(|s| s.kind != StepKind::SetAudience)));
    }

    fn access_app(id: &str, name: &str) -> AccessApp {
        AccessApp {
            id: id.into(),
            name: name.into(),
            app_type: super::super::access::SELF_HOSTED.into(),
            domain: "myapp.example.com".into(),
            aud: format!("aud-{id}"),
            domains: vec!["myapp.example.com".into()],
            policies: "p".into(),
        }
    }

    fn access_facts(providers: Vec<AccessProviderFact>) -> PlanFacts {
        PlanFacts {
            audience: Audience::SignedIn,
            gate: GateKind::CloudflareAccess,
            requested: Some("myapp.example.com".into()),
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            zones: vec![zone("example.com", "cloudflare")],
            directs: vec![direct(true)],
            access_providers: providers,
            ..base()
        }
    }

    fn provider(id: i32, covering: Result<Vec<AccessApp>, String>) -> AccessProviderFact {
        AccessProviderFact {
            id,
            name: format!("Access {id}"),
            covering,
        }
    }

    /// ADR 065 D9: Access only sees tunnel traffic, so direct ways in go;
    /// the app is made before the address is attached, and the gate set
    /// right after attaching, as for the Temps sign-in.
    #[test]
    fn an_access_plan_offers_only_tunnels_and_creates_the_app_before_attaching() {
        let plan = plan(&access_facts(vec![provider(4, Ok(vec![]))]));
        assert_eq!(plan.gate, Some(GateKind::CloudflareAccess));
        assert!(plan.blocked.is_none(), "{:?}", plan.blocked);
        assert!(!plan.options.is_empty());
        for option in &plan.options {
            assert!(option.way_in.starts_with("tunnel"), "{}", option.way_in);
            let kinds: Vec<StepKind> = option.steps.iter().map(|s| s.kind).collect();
            let app = kinds
                .iter()
                .position(|k| *k == StepKind::AccessApp)
                .expect("an AccessApp step");
            let attach = kinds
                .iter()
                .position(|k| *k == StepKind::AttachDomain)
                .expect("attach");
            let gate = kinds
                .iter()
                .position(|k| *k == StepKind::SetAudience)
                .expect("gate");
            assert!(app < attach && gate == attach + 1, "{kinds:?}");
            let keys: Vec<&str> = option.fields.iter().map(|f| f.key.as_str()).collect();
            assert!(keys.contains(&FIELD_ACCESS_EMAILS));
            assert!(keys.contains(&FIELD_ACCESS_EMAIL_DOMAINS));
            // One account: nothing to pick. No Temps sign-in list.
            assert!(!keys.contains(&FIELD_ACCESS_PROVIDER));
            assert!(!keys.contains(&FIELD_GATE_TEAMS));
            assert!(option
                .warnings
                .iter()
                .any(|w| w.contains("reach Temps directly are not offered")));
        }
    }

    #[test]
    fn an_access_plan_uses_an_app_that_already_covers_the_address() {
        let plan = plan(&access_facts(vec![
            provider(4, Ok(vec![])),
            provider(5, Ok(vec![access_app("a1", "team app")])),
        ]));
        let option = &plan.options[0];
        let step = option
            .steps
            .iter()
            .find(|s| s.kind == StepKind::AccessApp)
            .expect("step");
        assert!(step.label.contains("team app"), "{}", step.label);
        assert!(option.fields.iter().all(|f| f.key != FIELD_ACCESS_EMAILS));
        assert!(option
            .warnings
            .iter()
            .any(|w| w.contains("never edits or deletes it")));
    }

    #[test]
    fn several_access_accounts_ask_which_one_creates_the_app() {
        let plan = plan(&access_facts(vec![
            provider(4, Ok(vec![])),
            provider(5, Ok(vec![])),
        ]));
        let field = plan.options[0]
            .fields
            .iter()
            .find(|f| f.key == FIELD_ACCESS_PROVIDER)
            .expect("a provider choice");
        assert!(field.required);
        assert!(matches!(&field.kind, FieldKind::Choice { choices } if choices.len() == 2));
    }

    #[test]
    fn an_access_plan_without_a_token_points_at_where_one_is_added() {
        let plan = plan(&access_facts(vec![]));
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert!(blocked.reason.contains("No Cloudflare Access token"));
        assert_eq!(
            blocked.action.and_then(|a| a.href).as_deref(),
            Some(ACCESS_SETUP_PATH)
        );
    }

    #[test]
    fn an_unreadable_access_account_blocks_rather_than_risk_a_second_app() {
        let plan = plan(&access_facts(vec![provider(
            4,
            Err("token revoked".into()),
        )]));
        assert!(plan.options.is_empty());
        assert!(plan
            .blocked
            .expect("blocked")
            .reason
            .contains("token revoked"));
    }

    #[test]
    fn an_access_plan_with_no_tunnel_possible_says_why() {
        let facts = PlanFacts {
            tunnels: vec![],
            zones: vec![],
            tunnel_workers: vec![],
            served_by_workers: false,
            ..access_facts(vec![provider(4, Ok(vec![]))])
        };
        let plan = plan(&facts);
        assert!(plan.options.is_empty());
        assert!(plan
            .blocked
            .expect("blocked")
            .reason
            .contains("only sees traffic that comes through a Cloudflare tunnel"));
    }

    /// ADR-107 D5: when the control plane's own tunnel is ruled out, the
    /// Access refusal says why rather than only "add a worker".
    #[test]
    fn an_access_plan_says_why_the_control_plane_cannot_carry_it() {
        let facts = PlanFacts {
            tunnels: vec![],
            zones: vec![],
            tunnel_workers: vec![],
            served_by_workers: false,
            control_plane_tunnels: false,
            control_plane_tunnel_refusal: Some(
                "This server does not run the proxy in the same process as the console.".into(),
            ),
            ..access_facts(vec![provider(4, Ok(vec![]))])
        };
        let reason = plan(&facts).blocked.expect("blocked").reason;
        assert!(
            reason.contains(
                "A tunnel on the control plane is not an option: this server does not run \
                 the proxy in the same process as the console."
            ),
            "{reason}"
        );
    }

    #[test]
    fn a_new_covering_access_app_changes_the_fingerprint_and_others_hash_as_before() {
        let before = access_facts(vec![provider(4, Ok(vec![]))]);
        let after = access_facts(vec![provider(4, Ok(vec![access_app("a1", "x")]))]);
        let host = Some("myapp.example.com");
        assert_ne!(fingerprint(&before, host), fingerprint(&after, host));
        // A public plan carries no gate part at all.
        let public = PlanFacts {
            audience: Audience::Public,
            ..before.clone()
        };
        let public_other_gate = PlanFacts {
            gate: GateKind::Temps,
            access_providers: vec![],
            ..public.clone()
        };
        assert_eq!(
            fingerprint(&public, host),
            fingerprint(&public_other_gate, host)
        );
    }

    #[test]
    fn access_policy_answers_take_lists_or_text_and_need_someone() {
        let answers = |pairs: Vec<(&str, serde_json::Value)>| {
            pairs
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let policy = access_policy_answer(&answers(vec![
            (FIELD_ACCESS_EMAILS, serde_json::json!(["Ana@Example.com"])),
            (
                FIELD_ACCESS_EMAIL_DOMAINS,
                serde_json::json!("@example.org, example.net"),
            ),
        ]))
        .expect("valid");
        assert_eq!(policy.emails, vec!["ana@example.com"]);
        assert_eq!(policy.email_domains, vec!["example.net", "example.org"]);
        assert!(access_policy_answer(&answers(vec![])).is_err());
        assert!(access_policy_answer(&answers(vec![(
            FIELD_ACCESS_EMAILS,
            serde_json::json!([1])
        )]))
        .is_err());
    }

    fn tailnet_report() -> TailscaleReport {
        TailscaleReport {
            consent: true,
            root: true,
            state: temps_core::tailnet::TailscaleState::Ready,
            version: Some("1.94.1".into()),
            backend_state: Some("Running".into()),
            dns_name: Some("homelab.example.ts.net".into()),
            tailnet: Some("example.ts.net".into()),
            magic_dns: true,
            cert_domains: vec!["homelab.example.ts.net".into()],
            addresses: vec!["100.101.102.103".into()],
            ..TailscaleReport::default()
        }
    }

    /// ADR-117 D3: an audience no provider plans is the engine's. Private
    /// addresses still get a worker's own listener, never a tailnet way in;
    /// anything else private is not offered.
    #[test]
    fn without_a_provider_that_plans_private_addresses_only_the_listener_is_offered() {
        let none = ProviderRegistry::of(Vec::new());
        let listener = super::plan(&private_facts(), &none);
        assert_eq!(kinds(&listener), vec![PlanOptionKind::PrivateWorker]);
        assert_eq!(
            super::address_for_audience(&private_facts(), &none),
            Ok(Some("internal.example.com".into()))
        );

        let machine_name = super::plan(
            &PlanFacts {
                requested: Some("homelab.example.ts.net".into()),
                ..serve_facts()
            },
            &none,
        );
        assert!(!kinds(&machine_name).contains(&PlanOptionKind::TailscaleServe));

        let tailnet_users = super::plan(
            &PlanFacts {
                audience: Audience::TailnetUsers,
                ..serve_facts()
            },
            &none,
        );
        assert!(tailnet_users.options.is_empty());
        assert!(tailnet_users
            .blocked
            .expect("blocked")
            .reason
            .starts_with("Temps cannot plan an address"));
    }

    fn tailnet_worker() -> TailnetWorkerFact {
        TailnetWorkerFact {
            id: 2,
            name: "homelab".into(),
            report: tailnet_report(),
            minutes_ago: 1,
            listener_on_tailscale: None,
        }
    }

    fn serve_facts() -> PlanFacts {
        PlanFacts {
            audience: Audience::Private,
            requested: None,
            private_workers: Vec::new(),
            tailnet_workers: vec![tailnet_worker()],
            suggested_private_worker: Some("homelab".into()),
            ..base()
        }
    }

    /// ADR 065 D1: with nothing asked for, a worker whose owner allowed
    /// Serve offers its own name, and nothing goes to DNS or `domains`.
    #[test]
    fn a_private_plan_offers_the_machine_name_of_a_consenting_worker() {
        let facts = serve_facts();
        assert_eq!(
            address_for_audience(&facts),
            Ok(Some("homelab.example.ts.net".into()))
        );
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::TailscaleServe]);
        assert_eq!(plan.address.as_deref(), Some("homelab.example.ts.net"));
        let option = &plan.options[0];
        assert_eq!(option.way_in, "private:homelab");
        assert_eq!(
            option.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::ConfigureTailscaleServe,
                StepKind::CheckReachability
            ]
        );
        assert!(option.warnings[0].contains("Another app on `homelab` needs a Service name"));
        assert!(option.warnings[1].contains("public certificate logs"));

        // Asked for by name, the same option.
        let asked = plan_of(&PlanFacts {
            requested: Some("HOMELAB.example.ts.net.".into()),
            ..serve_facts()
        });
        assert_eq!(kinds(&asked), vec![PlanOptionKind::TailscaleServe]);
    }

    /// ADR-115 D6: what runs on the control plane is never suggested an
    /// idle worker's tailnet name, which that worker cannot serve; this
    /// machine's own private listener is planned instead.
    #[test]
    fn a_control_plane_app_is_not_offered_an_idle_workers_machine_name() {
        let facts = PlanFacts {
            served_by_workers: false,
            zones: vec![zone("example.com", "cloudflare")],
            private_workers: vec![control_plane_fact(None)],
            ..serve_facts()
        };
        assert_eq!(
            address_for_audience(&facts),
            Ok(Some("myapp.example.com".into()))
        );
        let plan = plan_of(&facts);
        assert!(plan.blocked.is_none(), "{:?}", plan.blocked);
        assert_eq!(plan.options[0].kind, PlanOptionKind::PrivateWorker);
        assert_eq!(plan.options[0].way_in, "private:this machine");

        // With no zone to put a listener's record in, nothing a worker
        // would serve is suggested either.
        let no_zone = PlanFacts {
            zones: Vec::new(),
            ..facts
        };
        assert_eq!(address_for_audience(&no_zone), Ok(None));
    }

    /// ADR 065 D1/D5: a name under the tailnet that is no machine's needs
    /// a Service, which only a tagged device can host.
    #[test]
    fn a_service_name_on_an_untagged_worker_is_refused_with_d5s_message() {
        let plan = plan_of(&PlanFacts {
            requested: Some("myapp.example.ts.net".into()),
            ..serve_facts()
        });
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert_eq!(
            blocked.reason,
            tailnet_messages::not_tagged("homelab", "a user", "homelab.example.ts.net")
        );
        assert_eq!(
            blocked.action.and_then(|a| a.command).as_deref(),
            Some("sudo tailscale up --advertise-tags=tag:temps")
        );
    }

    fn service_facts() -> PlanFacts {
        let mut worker = tailnet_worker();
        worker.report.tags = vec!["tag:temps".into()];
        PlanFacts {
            requested: Some("myapp.example.ts.net".into()),
            tailnet_workers: vec![worker],
            install_id: "inst1".into(),
            ..serve_facts()
        }
    }

    fn credential(refusal: Option<&str>) -> TailscaleCredentialFact {
        TailscaleCredentialFact {
            id: 31,
            name: "tailscale".into(),
            refusal: refusal.map(str::to_string),
        }
    }

    /// ADR 065 D1/D2/D4: with no credential, the Service way in asks for
    /// one, says the scope is tailnet-wide, and shows the autoApprovers
    /// snippet; it never approves.
    #[test]
    fn a_service_name_is_offered_with_a_pasted_oauth_client() {
        let plan = plan_of(&service_facts());
        assert_eq!(
            kinds(&plan),
            vec![PlanOptionKind::TailscaleServiceWithCredential]
        );
        let option = &plan.options[0];
        assert_eq!(
            option.steps.iter().map(|s| s.kind).collect::<Vec<_>>(),
            vec![
                StepKind::SaveTailscaleCredential,
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::DefineTailscaleService,
                StepKind::ConfigureTailscaleServe,
                StepKind::WaitForServiceApproval,
                StepKind::CheckReachability,
            ]
        );
        assert_eq!(
            option
                .fields
                .iter()
                .map(|f| f.key.as_str())
                .collect::<Vec<_>>(),
            TailscaleFactory::fields()
                .iter()
                .map(|f| f.key.clone())
                .collect::<Vec<_>>()
        );
        assert!(option.warnings[0]
            .contains("\"autoApprovers\": {\"services\": {\"svc:myapp\": [\"tag:temps\"]}}"));
        assert!(option.warnings[0].contains("never approves hosts itself"));
        assert!(option.warnings.iter().any(|w| w.contains("tailnet-wide")));
        assert!(option.steps[3].label.contains("Create `svc:myapp`"));
    }

    /// ADR 065 D1: with a usable credential the Service is the first
    /// choice, before the machine name; one whose scopes fail is refused
    /// with D5's message and is never worked around.
    #[test]
    fn a_usable_credential_makes_the_service_the_first_choice() {
        let facts = PlanFacts {
            requested: None,
            tailscale_credential: Some(credential(None)),
            ..service_facts()
        };
        let address = address_for_audience(&facts)
            .expect("an address")
            .expect("suggested");
        assert!(address.ends_with(".example.ts.net"), "{address}");
        assert_ne!(address, "homelab.example.ts.net");
        let plan = plan_of(&PlanFacts {
            requested: Some("myapp.example.ts.net".into()),
            ..facts.clone()
        });
        assert_eq!(kinds(&plan), vec![PlanOptionKind::TailscaleService]);
        assert!(plan.options[0].fields.is_empty());
        assert!(!plan.options[0]
            .steps
            .iter()
            .any(|s| s.kind == StepKind::SaveTailscaleCredential));

        let refused = plan_of(&PlanFacts {
            tailscale_credential: Some(credential(Some(tailnet_messages::CREDENTIAL_SCOPE))),
            ..service_facts()
        });
        assert!(refused.options.is_empty());
        assert_eq!(
            refused.blocked.expect("blocked").reason,
            tailnet_messages::CREDENTIAL_SCOPE
        );
    }

    /// ADR 065 D4: a Service at the name that this install did not make
    /// is never used; this install's own is, only as Temps defines it; an
    /// unreadable name offers nothing.
    #[test]
    fn a_service_temps_did_not_make_is_never_offered() {
        let seen = |definition: ServiceDefinition| PlanFacts {
            service_seen: Some(("svc:myapp".into(), ServiceSeen::Found(definition))),
            tailscale_credential: Some(credential(None)),
            ..service_facts()
        };
        let foreign = plan_of(&seen(ServiceDefinition {
            name: "svc:myapp".into(),
            addrs: vec!["100.100.1.9".into()],
            comment: "the media server".into(),
            ports: vec!["tcp:443".into()],
            tags: vec!["tag:media".into()],
        }));
        assert!(foreign.options.is_empty());
        assert_eq!(
            foreign.blocked.expect("blocked").reason,
            tailnet_messages::service_taken("svc:myapp")
        );

        let other_install = plan_of(&seen(ServiceDefinition::fixed(
            "svc:myapp",
            "tag:temps",
            &tailscale::marker("another-install", 3),
        )));
        assert!(other_install.options.is_empty());

        let ours = plan_of(&seen(ServiceDefinition::fixed(
            "svc:myapp",
            "tag:temps",
            &tailscale::marker("inst1", 3),
        )));
        assert_eq!(kinds(&ours), vec![PlanOptionKind::TailscaleService]);
        assert!(ours.options[0].steps[2]
            .label
            .contains("which this Temps install made"));

        let mut changed =
            ServiceDefinition::fixed("svc:myapp", "tag:temps", &tailscale::marker("inst1", 3));
        changed.ports.push("tcp:8443".into());
        let changed = plan_of(&seen(changed));
        assert!(changed.options.is_empty());
        assert!(changed
            .blocked
            .expect("blocked")
            .reason
            .contains("Temps never changes a Service"));

        let unreadable = plan_of(&PlanFacts {
            service_seen: Some((
                "svc:myapp".into(),
                ServiceSeen::Unreadable("403 Forbidden".into()),
            )),
            ..service_facts()
        });
        assert!(unreadable.options.is_empty());
        assert!(unreadable
            .blocked
            .expect("blocked")
            .reason
            .contains("403 Forbidden"));
    }

    /// ADR 065 D5: each reason the worker cannot serve its name, in the
    /// agent's order, with D5's message.
    #[test]
    fn the_machine_name_is_refused_with_d5s_message_for_each_cause() {
        let refused = |edit: &dyn Fn(&mut TailnetWorkerFact)| {
            let mut worker = tailnet_worker();
            edit(&mut worker);
            let facts = PlanFacts {
                requested: Some("homelab.example.ts.net".into()),
                tailnet_workers: vec![worker],
                ..serve_facts()
            };
            let plan = plan_of(&facts);
            assert!(plan.options.is_empty(), "{:?}", plan.options);
            plan.blocked.expect("blocked")
        };
        let no_consent = refused(&|w| w.report.consent = false);
        assert_eq!(
            no_consent.reason,
            "Run `temps agent ingress private --listen tailscale --tailscale-serve` on `homelab`."
        );
        assert_eq!(
            no_consent.action.and_then(|a| a.command).as_deref(),
            Some(temps_core::tailnet::TAILSCALE_SERVE_COMMAND)
        );
        assert!(refused(&|w| {
            w.report.root = false;
            w.report.user = Some("temps".into());
        })
        .reason
        .contains("runs as `temps`"));
        assert!(
            refused(&|w| w.report.state = temps_core::tailnet::TailscaleState::NoSocket)
                .reason
                .contains("/var/run/tailscale/tailscaled.sock")
        );
        assert!(refused(&|w| {
            w.report.state = temps_core::tailnet::TailscaleState::Unsupported;
            w.report.version = Some("1.90.2".into());
        })
        .reason
        .contains("Temps needs 1.94 or later"));
        assert!(
            refused(&|w| w.report.backend_state = Some("NeedsLogin".into()))
                .reason
                .contains("`NeedsLogin`")
        );
        assert!(refused(&|w| w.report.magic_dns = false)
            .reason
            .starts_with("MagicDNS is off for tailnet `example.ts.net`"));
        assert!(refused(&|w| w.report.cert_domains.clear())
            .reason
            .starts_with("HTTPS certificates are off for tailnet `example.ts.net`"));
        assert!(
            refused(&|w| w.report.port_443_held_by = Some("http://127.0.0.1:3000".into()))
                .reason
                .contains("already serves `http://127.0.0.1:3000`")
        );
        assert!(refused(&|w| w.report.port_443_funnel = true)
            .reason
            .contains("Tailscale Funnel"));
        assert!(refused(&|w| w.minutes_ago = 45)
            .reason
            .contains("has not reported for 45 minutes"));
        // ADR 065 D1: the phase 2 listener on the same Tailscale address.
        assert!(refused(
            &|w| w.listener_on_tailscale = Some("100.101.102.103".parse().expect("ip"))
        )
        .reason
        .contains("already serves private addresses on 100.101.102.103:443"));
    }

    /// ADR 065 D1: the listener and the machine name never share a worker's
    /// Tailscale address, refused whichever comes second.
    #[test]
    fn the_listener_is_refused_where_serve_holds_the_tailscale_address() {
        let facts = PlanFacts {
            serve_entries: vec![ServeEntryFact {
                node_id: 2,
                hostname: "homelab.example.ts.net".into(),
                via: "tailscale_serve".into(),
                service: None,
                removing: false,
            }],
            ..private_facts()
        };
        let plan = plan_of(&facts);
        assert!(plan.options.is_empty());
        let reason = plan.blocked.expect("blocked").reason;
        assert!(
            reason.contains("serves `homelab.example.ts.net` with Tailscale Serve"),
            "{reason}"
        );
        // An entry being removed no longer holds it.
        let mut removing = facts.clone();
        removing.serve_entries[0].removing = true;
        assert_eq!(
            kinds(&plan_of(&removing)),
            vec![PlanOptionKind::PrivateWorker]
        );
        // ...but the machine name waits for it to go.
        let waiting = plan_of(&PlanFacts {
            serve_entries: removing.serve_entries.clone(),
            ..serve_facts()
        });
        assert!(waiting.options.is_empty());
    }

    /// Nothing asked for, no listener and a worker that cannot serve its
    /// name: the plan says why that worker cannot.
    #[test]
    fn with_no_way_in_the_consenting_workers_problem_is_shown() {
        let mut worker = tailnet_worker();
        worker.report.magic_dns = false;
        let plan = plan_of(&PlanFacts {
            tailnet_workers: vec![worker],
            zones: vec![zone("example.com", "cloudflare")],
            ..serve_facts()
        });
        assert!(plan.options.is_empty());
        assert!(plan
            .blocked
            .expect("blocked")
            .reason
            .starts_with("MagicDNS is off"));
    }

    /// The plan is held to what the worker reported (ADR 064 D4).
    #[test]
    fn the_fingerprint_follows_the_workers_tailscale_report() {
        let facts = serve_facts();
        let mut changed = serve_facts();
        changed.tailnet_workers[0].report.port_443_held_by = Some("http://127.0.0.1:3000".into());
        let name = Some("homelab.example.ts.net");
        assert_ne!(fingerprint(&facts, name), fingerprint(&changed, name));
        // Inside checks change on every pass and do not stale a plan.
        let mut checked = serve_facts();
        checked.tailnet_workers[0].report.checks = vec![temps_core::tailnet::TailnetCheck {
            address_id: "custom:4".into(),
            hostname: "homelab.example.ts.net".into(),
            outcome: temps_core::tailnet::TailnetCheckOutcome::Reachable,
            message: String::new(),
        }];
        assert_eq!(fingerprint(&facts, name), fingerprint(&checked, name));
    }

    fn alice() -> Vec<temps_core::tailnet::TailnetPrincipal> {
        vec![temps_core::tailnet::TailnetPrincipal::parse("alice@example.com").expect("a login")]
    }

    fn users_facts() -> PlanFacts {
        PlanFacts {
            audience: Audience::TailnetUsers,
            principals: alice(),
            identity_workers: vec!["homelab".into()],
            ..serve_facts()
        }
    }

    /// ADR 065 D6: an empty list is refused by the plan; nothing is made
    /// reachable to nobody.
    #[test]
    fn a_tailnet_users_plan_needs_someone_listed() {
        let plan = plan_of(&PlanFacts {
            principals: Vec::new(),
            ..users_facts()
        });
        assert!(plan.options.is_empty());
        assert_eq!(plan.audience, Audience::TailnetUsers);
        assert_eq!(
            plan.blocked.expect("blocked").reason,
            tailnet_messages::NO_PRINCIPALS
        );
    }

    #[test]
    fn a_tailnet_users_plan_serves_the_machine_name_and_says_who_is_admitted() {
        let plan = plan_of(&users_facts());
        assert_eq!(kinds(&plan), vec![PlanOptionKind::TailscaleServe]);
        assert_eq!(plan.audience, Audience::TailnetUsers);
        assert_eq!(plan.principals, alice());
        let option = &plan.options[0];
        assert!(option.recommended);
        assert!(
            option.warnings[0]
                .starts_with("Only alice@example.com can open homelab.example.ts.net"),
            "{:?}",
            option.warnings
        );
        let audience = option
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetAudience)
            .expect("an audience step");
        assert!(
            audience.label.contains("only for alice@example.com"),
            "{}",
            audience.label
        );
    }

    /// D6: an agent that cannot check who a visitor is never gets the
    /// address; the plan says which agent to update.
    #[test]
    fn a_tailnet_users_plan_refuses_a_worker_whose_agent_cannot_check_identity() {
        let plan = plan_of(&PlanFacts {
            identity_workers: Vec::new(),
            ..users_facts()
        });
        assert!(plan.options.is_empty());
        let reason = plan.blocked.expect("blocked").reason;
        assert!(reason.contains("Update the agent on `homelab`"), "{reason}");
    }

    /// D6: on the private listener whois needs a Tailscale listener and
    /// the owner's consent; without either the plan says what to do.
    #[test]
    fn a_tailnet_users_listener_needs_tailscale_and_the_owners_consent() {
        let listener = || PlanFacts {
            audience: Audience::TailnetUsers,
            principals: alice(),
            identity_workers: vec!["homelab".into()],
            ..private_facts()
        };
        let plan = plan_of(&listener());
        assert!(plan.options.is_empty());
        let blocked = plan.blocked.expect("blocked");
        assert_eq!(
            blocked.reason,
            tailnet_messages::users_need_consent("homelab")
        );
        let action = blocked.action.expect("action");
        assert_eq!(action.kind, ActionKind::RunCommand);
        assert_eq!(
            action.command.as_deref(),
            Some(temps_core::tailnet::TAILSCALE_SERVE_COMMAND)
        );

        let mut off_tailnet = private_worker_fact(None);
        off_tailnet.tailscale = false;
        off_tailnet.listener = Some("192.168.1.20".parse().expect("ip"));
        let plan = plan_of(&PlanFacts {
            private_workers: vec![off_tailnet],
            ..listener()
        });
        assert!(plan.options.is_empty());
        assert_eq!(
            plan.blocked.expect("blocked").reason,
            tailnet_messages::users_need_tailnet("192.168.1.20")
        );
    }

    // ----- ADR 069 D3: what is possible before an address is asked for ---

    /// The user's example: production runs on the control plane. A public
    /// address is still possible through a direct ingress, and the choice
    /// says up front why no tunnel is offered.
    #[test]
    fn a_choice_says_why_no_tunnel_is_offered_on_the_control_plane() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            directs: vec![direct(true)],
            served_by_workers: false,
            ..base()
        };
        let choice = choice(&facts);
        assert!(choice.available);
        assert!(choice.blocked.is_none());
        assert!(!choice.ways_in.is_empty());
        assert!(choice
            .ways_in
            .iter()
            .all(|w| !w.way_in.starts_with("tunnel:")));
        assert!(choice.ways_in[0].recommended);
        assert_eq!(choice.not_offered.len(), 1);
        assert!(
            choice.not_offered[0]
                .reason
                .contains("runs on the control plane"),
            "{:?}",
            choice.not_offered
        );
    }

    // ----- ADR-107 D5: a tunnel on the control plane -------------------

    /// A single server: the environment runs on the control plane, no
    /// worker exists, and this control plane runs connectors.
    /// Replicas on the control plane and on a worker: the workers serve it,
    /// so node 0 is not asked to serve it privately.
    #[test]
    fn a_mixed_deployment_does_not_run_on_the_control_plane_alone() {
        let only_here = PlanFacts {
            deployed: true,
            ..PlanFacts::default()
        };
        assert!(runs_on_control_plane(&only_here));
        let mixed = PlanFacts {
            some_on_workers: true,
            ..only_here
        };
        assert!(!runs_on_control_plane(&mixed));
    }

    /// The console's own address is refused when asked for, so it is never
    /// suggested either, for a public plan or a private listener.
    #[test]
    fn the_console_address_is_never_suggested() {
        let facts = PlanFacts {
            zones: vec![zone("example.com", "cloudflare")],
            requested: None,
            platform_hosts: vec!["myapp.example.com".into()],
            ..single_server()
        };
        assert_eq!(suggest_address(&facts), None);
        assert_eq!(
            crate::providers::tailscale::plan::planned_private_address(&facts),
            Ok(None)
        );
        let other = PlanFacts {
            platform_hosts: vec!["console.example.com".into()],
            ..facts
        };
        assert_eq!(
            suggest_address(&other).as_deref(),
            Some("myapp.example.com")
        );
    }

    fn single_server() -> PlanFacts {
        PlanFacts {
            served_by_workers: false,
            control_plane_tunnels: true,
            zones: vec![zone("example.com", "cloudflare")],
            cloudflare_accounts: vec![NamedId {
                id: 3,
                name: "cf".into(),
            }],
            ..base()
        }
    }

    fn on_control_plane(mut tunnel: TunnelFact) -> TunnelFact {
        tunnel.on_control_plane = true;
        tunnel.on_workers = false;
        tunnel
    }

    #[test]
    fn a_control_plane_environment_is_offered_a_new_tunnel_on_the_control_plane() {
        let facts = single_server();
        let plan = plan(&facts);
        assert_eq!(kinds(&plan), vec![PlanOptionKind::NewTunnel]);
        let option = &plan.options[0];
        assert_eq!(option.title, "Create a tunnel on the control plane");
        assert!(option
            .steps
            .iter()
            .any(|s| s.label == "Wait for the control plane to connect"));
        assert_eq!(
            new_tunnel_node(&facts),
            Some(NamedId {
                id: temps_core::CONTROL_PLANE_NODE_ID,
                name: CONTROL_PLANE_NAME.into(),
            })
        );

        let choice = choice(&facts);
        assert!(choice.available);
        assert!(choice.ways_in.iter().any(|w| w.way_in == "tunnel:new"));
        assert!(choice.not_offered.is_empty(), "{:?}", choice.not_offered);
    }

    /// A worker that does not serve the environment is not where its
    /// tunnel goes; the control plane is.
    #[test]
    fn a_worker_that_does_not_serve_the_environment_is_passed_over() {
        let facts = PlanFacts {
            tunnel_workers: vec![worker()],
            ..single_server()
        };
        assert_eq!(
            new_tunnel_node(&facts).map(|n| n.id),
            Some(temps_core::CONTROL_PLANE_NODE_ID)
        );
        // Served by workers: the worker stays first.
        let facts = PlanFacts {
            served_by_workers: true,
            ..facts
        };
        assert_eq!(new_tunnel_node(&facts).map(|n| n.id), Some(worker().id));
    }

    #[test]
    fn a_tunnel_on_the_control_plane_carries_a_control_plane_environment() {
        let facts = PlanFacts {
            tunnels: vec![on_control_plane(tunnel(
                "homelab",
                "example.com",
                "example.com",
            ))],
            requested: Some("shop.example.com".into()),
            ..single_server()
        };
        let plan = plan(&facts);
        assert!(
            kinds(&plan).contains(&PlanOptionKind::ExistingTunnel),
            "{:?}",
            kinds(&plan)
        );
        assert_eq!(
            suggest_address(&PlanFacts {
                requested: None,
                ..facts.clone()
            })
            .as_deref(),
            Some("myapp.example.com")
        );
    }

    /// Every replica must serve it: a tunnel that also runs on a worker does
    /// not carry an environment only the control plane serves, and the plan
    /// says how to fix that.
    #[test]
    fn a_tunnel_with_a_worker_replica_does_not_carry_a_control_plane_environment() {
        let mut mixed = tunnel("homelab", "example.com", "example.com");
        mixed.on_control_plane = true;
        let facts = PlanFacts {
            tunnels: vec![mixed],
            requested: Some("shop.example.com".into()),
            ..single_server()
        };
        let plan = plan(&facts);
        assert!(!kinds(&plan).contains(&PlanOptionKind::ExistingTunnel));
        // The covering tunnel blocks a new one; the reason names the fix.
        let reason = plan.blocked.map(|b| b.reason).unwrap_or_default();
        assert!(
            reason.contains("runs on a worker, which does not serve production")
                && reason.contains("Run it on the control plane only"),
            "{reason}"
        );
    }

    /// The control plane cannot run a tunnel (its proxy is another
    /// process): nothing is offered, and the reason says why and points at
    /// the self-managed cloudflared.
    #[test]
    fn a_control_plane_that_cannot_run_a_tunnel_says_why() {
        let facts = PlanFacts {
            control_plane_tunnels: false,
            control_plane_tunnel_refusal: Some(
                "This server does not run the proxy in the same process as the console.".into(),
            ),
            directs: vec![direct(true)],
            ..single_server()
        };
        let choice = choice(&facts);
        assert!(choice
            .ways_in
            .iter()
            .all(|w| !w.way_in.starts_with("tunnel:")));
        assert_eq!(choice.not_offered.len(), 1, "{:?}", choice.not_offered);
        let reason = &choice.not_offered[0].reason;
        assert!(
            reason.contains("but this server does not run the proxy in the same process"),
            "{reason}"
        );
        assert!(reason.contains("run cloudflared yourself"), "{reason}");
    }

    /// A private-only allow list keeps tunnels out while direct ingress still
    /// fits: the choice is offered and says why no tunnel is.
    #[test]
    fn a_choice_says_why_a_private_allow_list_leaves_out_the_tunnel() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            tunnel_workers: vec![worker()],
            directs: vec![direct(true)],
            zones: vec![zone("example.com", "cloudflare")],
            private_rule: Some(PrivateAllowList {
                rule: "the IP access allow list of environment `production`".into(),
                cidr: "100.64.0.0/10".into(),
            }),
            ..base()
        };
        let choice = choice(&facts);
        assert!(choice.available);
        assert!(choice
            .ways_in
            .iter()
            .all(|w| !w.way_in.starts_with("tunnel:")));
        assert_eq!(choice.not_offered.len(), 1, "{:?}", choice.not_offered);
        let reason = &choice.not_offered[0].reason;
        assert!(
            reason.contains("100.64.0.0/10") && reason.contains("environment `production`"),
            "{reason}"
        );
        // Without the rule a tunnel is offered and nothing is left out.
        let choice = super::choice(
            &PlanFacts {
                private_rule: None,
                ..facts
            },
            &ProviderRegistry::builtin(),
        );
        assert!(choice
            .ways_in
            .iter()
            .any(|w| w.way_in.starts_with("tunnel:")));
        assert!(choice.not_offered.is_empty());
    }

    /// With nothing but a tunnel, the same environment cannot be public at
    /// all, and the reason is the planner's.
    #[test]
    fn a_choice_is_unavailable_with_the_planners_reason() {
        let facts = PlanFacts {
            tunnels: vec![tunnel("homelab", "example.com", "example.com")],
            served_by_workers: false,
            ..base()
        };
        let choice = choice(&facts);
        assert!(!choice.available);
        assert!(choice.ways_in.is_empty());
        assert!(choice.not_offered.is_empty());
        let blocked = choice.blocked.expect("blocked");
        assert!(
            blocked.reason.contains("runs on the control plane"),
            "{}",
            blocked.reason
        );
        // The plan the user would get says the same.
        assert_eq!(
            plan(&facts).blocked.expect("blocked").reason,
            blocked.reason
        );
    }

    /// A choice is for the environment, not for whatever address the facts
    /// were gathered with.
    #[test]
    fn a_choice_ignores_the_address_asked_for() {
        let facts = PlanFacts {
            requested: Some("localhost".into()),
            directs: vec![direct(true)],
            ..base()
        };
        assert!(plan(&facts).options.is_empty());
        assert!(choice(&facts).available);
    }

    /// ADR 065 D6: before anyone is listed, `tailnet_users` is available
    /// when a way in can tell who a visitor is, and the plan to apply still
    /// refuses an empty list.
    #[test]
    fn a_tailnet_users_choice_is_judged_before_anyone_is_listed() {
        let unlisted = PlanFacts {
            principals: Vec::new(),
            ..users_facts()
        };
        let choice = choice(&unlisted);
        assert!(choice.available, "{:?}", choice.blocked);
        assert_eq!(choice.audience, Audience::TailnetUsers);
        assert_eq!(
            choice.ways_in.iter().map(|w| w.kind).collect::<Vec<_>>(),
            vec![PlanOptionKind::TailscaleServe]
        );
        assert!(plan_of(&unlisted).options.is_empty());

        // An agent that cannot check identities leaves nothing to offer.
        let unchecked = PlanFacts {
            identity_workers: Vec::new(),
            ..unlisted
        };
        let choice = super::choice(&unchecked, &ProviderRegistry::builtin());
        assert!(!choice.available);
        assert!(choice.blocked.is_some());
    }

    /// Only `signed_in` names a gate.
    #[test]
    fn a_choice_names_the_gate_only_for_signed_in() {
        let public = choice(&PlanFacts {
            directs: vec![direct(true)],
            ..base()
        });
        assert_eq!(public.gate, None);
        let signed_in = choice(&PlanFacts {
            audience: Audience::SignedIn,
            gate: GateKind::Temps,
            directs: vec![direct(true)],
            ..base()
        });
        assert_eq!(signed_in.gate, Some(GateKind::Temps));
    }

    /// `example.com` at Cloudflare, with the provider limited to
    /// `apps.example.com` (a delegated subdomain).
    fn scoped_zone(proxied_by_default: bool) -> ZoneFact {
        ZoneFact {
            record_scope: temps_dns::RecordScope::parse(&["apps.example.com"])
                .expect("valid scope"),
            proxied_by_default,
            ..zone("example.com", "cloudflare")
        }
    }

    fn scoped_facts(requested: Option<&str>, takes_port_80: bool) -> PlanFacts {
        PlanFacts {
            directs: vec![direct(takes_port_80)],
            zones: vec![scoped_zone(false)],
            cloudflare_accounts: vec![NamedId {
                id: 3,
                name: "cf".into(),
            }],
            tunnel_workers: vec![worker()],
            requested: requested.map(Into::into),
            ..base()
        }
    }

    #[test]
    fn a_zone_admits_only_names_in_its_providers_scope() {
        let zones = vec![scoped_zone(false)];
        for inside in ["apps.example.com", "myapp.apps.example.com"] {
            assert!(zone_for(inside, &zones).is_some(), "{inside}");
            assert!(zone_scoped_out(inside, &zones).is_none(), "{inside}");
        }
        for outside in [
            "example.com",
            "myapp.example.com",
            "myapp.evilapps.example.com",
        ] {
            assert!(zone_for(outside, &zones).is_none(), "{outside}");
            assert_eq!(
                zone_scoped_out(outside, &zones).map(|z| z.domain.as_str()),
                Some("example.com"),
                "{outside}"
            );
        }
        // Not in the zone at all: neither.
        assert!(zone_for("apps.example.com.attacker.test", &zones).is_none());
        assert!(zone_scoped_out("apps.example.com.attacker.test", &zones).is_none());
    }

    /// Addresses are suggested where the scope lets Temps write: under the
    /// scope's entries inside the zone, or under the zone itself when an
    /// entry is the zone's apex or a parent of it.
    #[test]
    fn suggestions_follow_the_scope_including_one_above_the_zone() {
        assert_eq!(
            scoped_zone(false).suggestion_domains(),
            vec!["apps.example.com".to_string()]
        );
        for wider in ["example.com", "sub.example.com"] {
            let zone = ZoneFact {
                record_scope: temps_dns::RecordScope::parse(&[wider]).expect("valid scope"),
                ..zone("sub.example.com", "cloudflare")
            };
            assert_eq!(
                zone.suggestion_domains(),
                vec!["sub.example.com".to_string()],
                "{wider}"
            );
        }
    }

    /// A whole-zone parent and a scoped child zone: the DNS service writes
    /// through the most specific zone, so an address in the child but
    /// outside its scope is scoped out, not planned on the parent (whose
    /// writes would go through the child and be refused).
    #[test]
    fn the_most_specific_zone_decides_even_when_a_parent_would_admit_the_address() {
        let child = ZoneFact {
            record_scope: temps_dns::RecordScope::parse(&["apps.sub.example.com"])
                .expect("valid scope"),
            ..zone("sub.example.com", "cloudflare")
        };
        let zones = vec![zone("example.com", "cloudflare"), child];

        // In the child, outside its scope: refused, even though the parent
        // has no scope.
        assert!(zone_for("x.sub.example.com", &zones).is_none());
        assert_eq!(
            zone_scoped_out("x.sub.example.com", &zones).map(|z| z.domain.as_str()),
            Some("sub.example.com")
        );
        // In the child's scope: the child.
        assert_eq!(
            zone_for("x.apps.sub.example.com", &zones).map(|z| z.domain.as_str()),
            Some("sub.example.com")
        );
        // Only in the parent: the parent.
        assert_eq!(
            zone_for("x.example.com", &zones).map(|z| z.domain.as_str()),
            Some("example.com")
        );
        assert!(zone_scoped_out("x.example.com", &zones).is_none());

        let reason = scoped_out_reason(&zones[1], "x.sub.example.com");
        assert!(!reason.contains("  "), "{reason}");
        assert!(
            reason.contains("so Temps cannot write x.sub.example.com's DNS record"),
            "{reason}"
        );
    }

    #[test]
    fn a_scoped_provider_writes_the_record_for_an_address_in_its_scope() {
        let planned = plan(&scoped_facts(Some("myapp.apps.example.com"), true));
        // Temps writes the record (directly, or the tunnel's CNAME): no
        // "record you add".
        assert_eq!(
            kinds(&planned),
            vec![PlanOptionKind::DirectManagedDns, PlanOptionKind::NewTunnel]
        );
        let direct = &planned.options[0];
        assert_eq!(direct.title, "Straight to edge-1");
        assert!(direct.steps.iter().any(|s| s.kind == StepKind::SetDnsRecord
            && s.label
                .contains("Point myapp.apps.example.com at 203.0.113.5 in example.com")));
        // The tunnel's DNS lives in the provider's real zone.
        assert!(planned.options[1]
            .steps
            .iter()
            .any(|s| s.label == "Let Temps manage DNS for example.com"));
    }

    #[test]
    fn a_scoped_provider_suggests_addresses_in_its_scope() {
        let planned = plan(&scoped_facts(None, true));
        assert_eq!(planned.address.as_deref(), Some("myapp.apps.example.com"));
    }

    #[test]
    fn an_address_outside_the_scope_falls_back_to_a_record_the_user_adds() {
        for host in ["myapp.example.com", "myapp.evilapps.example.com"] {
            let planned = plan(&scoped_facts(Some(host), true));
            assert_eq!(
                kinds(&planned),
                vec![PlanOptionKind::DirectManualDns],
                "{host}: no option may write a record outside the scope"
            );
            let warning = planned.options[0].warnings.join(" ");
            assert!(
                warning.contains(
                    "cf manages example.com but may only write records under apps.example.com"
                ),
                "{warning}"
            );
            assert!(warning.contains(host), "{warning}");
        }
        // Without a direct ingress for HTTP-01 nothing is left, and the
        // plan says why first.
        let planned = plan(&scoped_facts(Some("myapp.example.com"), false));
        assert!(planned.options.is_empty());
        let blocked = planned.blocked.expect("blocked");
        assert!(
            blocked
                .reason
                .contains("may only write records under apps.example.com"),
            "{}",
            blocked.reason
        );
    }

    fn direct_option(planned: &ReachabilityPlan) -> &PlanOption {
        planned
            .options
            .iter()
            .find(|o| o.kind == PlanOptionKind::DirectManagedDns)
            .expect("the direct option with managed DNS")
    }

    #[test]
    fn the_record_temps_writes_is_proxied_as_the_user_chooses() {
        let facts = PlanFacts {
            directs: vec![direct(true)],
            zones: vec![ZoneFact {
                proxied_by_default: true,
                ..zone("example.com", "cloudflare")
            }],
            requested: Some("myapp.example.com".into()),
            ..base()
        };
        let planned = plan(&facts);
        let option = direct_option(&planned);
        let field = option
            .fields
            .iter()
            .find(|f| f.key == FIELD_DNS_PROXY)
            .expect("the proxy choice");
        assert_eq!(field.placeholder.as_deref(), Some("proxied"));
        assert!(!field.required);
        assert_eq!(chosen_dns_proxy(option, None), Ok(Some(true)));
        assert_eq!(chosen_dns_proxy(option, Some("")), Ok(Some(true)));
        assert_eq!(chosen_dns_proxy(option, Some("dns_only")), Ok(Some(false)));
        assert!(chosen_dns_proxy(option, Some("orange")).is_err());
        assert!(option
            .steps
            .iter()
            .any(|s| s.label.ends_with("(proxied by cf, as the zone's default)")));

        // Applied DNS only, the step says so.
        let mut steps = option.steps.clone();
        place_dns_proxy_note(&mut steps, &facts.zones[0], "myapp.example.com", false);
        assert!(steps.iter().any(|s| s.kind == StepKind::SetDnsRecord
            && s.label == "Point myapp.example.com at 203.0.113.5 in example.com (DNS only: cf's proxy off)"));

        // A provider that cannot proxy asks nothing and writes DNS only.
        let facts = PlanFacts {
            zones: vec![zone("example.com", "route53")],
            ..facts
        };
        let planned = plan(&facts);
        let option = direct_option(&planned);
        assert!(option.fields.iter().all(|f| f.key != FIELD_DNS_PROXY));
        assert_eq!(chosen_dns_proxy(option, None), Ok(Some(false)));
    }

    #[test]
    fn a_record_below_the_free_certificate_is_dns_only_and_says_why() {
        let facts = PlanFacts {
            zones: vec![scoped_zone(true)],
            ..scoped_facts(Some("myapp.apps.example.com"), true)
        };
        let planned = plan(&facts);
        let option = direct_option(&planned);
        assert!(option.fields.iter().all(|f| f.key != FIELD_DNS_PROXY));
        assert_eq!(chosen_dns_proxy(option, None), Ok(Some(false)));
        assert!(option.steps.iter().any(|s| s.kind == StepKind::SetDnsRecord
            && s.label
                .ends_with("(DNS only: cf's free certificate does not cover it proxied)")));
        let warnings = option.warnings.join(" ");
        assert!(
            warnings.contains("free certificate covers one level below example.com only"),
            "{warnings}"
        );
        // The "turn proxying on" advice would not work here.
        assert!(!warnings.contains("turn on"), "{warnings}");
    }

    #[test]
    fn options_other_than_the_direct_one_answer_no_proxy_choice() {
        let planned = plan(&scoped_facts(Some("myapp.apps.example.com"), true));
        let tunnel = planned
            .options
            .iter()
            .find(|o| o.kind == PlanOptionKind::NewTunnel)
            .expect("tunnel");
        assert_eq!(chosen_dns_proxy(tunnel, Some("proxied")), Ok(None));
    }
}
