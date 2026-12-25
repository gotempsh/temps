// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! What the reachability API returns (ADR 064 D3, D4).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::edge_rules::{EdgeRulePurpose, HttpPolicy};
use crate::registry::SetupField;
use temps_core::environment_address::ReachExtent;
pub use temps_core::gate::{GateAllowList, GateKind};
use temps_core::UtcDateTime;

/// Who an address is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(rename_all = "snake_case")]
pub enum Audience {
    /// Anyone on the internet.
    #[default]
    Public,
    /// Only devices on the operator's private network. Reserved (phase 2).
    Private,
    /// People who sign in, behind the address's gate (ADR 065 D7).
    SignedIn,
    /// Private, and only the tailnet users and tags listed for the address
    /// (ADR 065 D6). Served only by an agent that checks who they are.
    TailnetUsers,
    /// A stored value this version does not know, written by a newer one.
    /// Served to nobody and never changed by a run, so a rolled-back
    /// control plane cannot widen it to a whole network (ADR 065 D6).
    Unsupported,
}

impl Audience {
    pub fn as_str(self) -> &'static str {
        match self {
            Audience::Public => temps_entities::audience::PUBLIC,
            Audience::Private => temps_entities::audience::PRIVATE,
            Audience::SignedIn => temps_entities::audience::SIGNED_IN,
            Audience::TailnetUsers => temps_entities::audience::TAILNET_USERS,
            Audience::Unsupported => "unsupported",
        }
    }

    /// Served only on private ways in (ADR 064 D5): `private`, and
    /// `tailnet_users`, which is private and narrower.
    pub fn is_private(self) -> bool {
        matches!(self, Audience::Private | Audience::TailnetUsers)
    }

    /// Whether this version can serve the audience. Anything else is
    /// served to nobody.
    pub fn is_served(self) -> bool {
        matches!(
            self,
            Audience::Public | Audience::Private | Audience::SignedIn | Audience::TailnetUsers
        )
    }

    /// The stored value. An unknown one is [`Audience::Unsupported`], never
    /// `private` or `public`: either would serve it to more people than it
    /// was meant for.
    pub fn parse(value: &str) -> Self {
        match value {
            temps_entities::audience::PUBLIC => Audience::Public,
            temps_entities::audience::PRIVATE => Audience::Private,
            temps_entities::audience::SIGNED_IN => Audience::SignedIn,
            temps_entities::audience::TAILNET_USERS => Audience::TailnetUsers,
            _ => Audience::Unsupported,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReachState {
    Reachable,
    NotReachable,
    /// Being set up; asks again shortly.
    Checking,
    /// Temps cannot tell from here.
    Unknown,
}

/// Where an address comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AddressSource {
    /// The environment's generated hostname under the preview domain.
    Generated,
    /// An environment domain.
    EnvironmentDomain,
    /// A project custom domain.
    CustomDomain,
    /// The environment domain under a tunnel's zone (ADR 068 D3).
    TunnelHost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// Open the *Make it reachable* flow.
    MakeReachable,
    /// Deploy the environment.
    Deploy,
    /// Add or fix a DNS record, as `detail` says.
    SetDnsRecord,
    /// Look at the tunnel or the ingress setup page.
    OpenIngress,
    /// Look at the worker.
    OpenWorker,
    /// Wait; Temps is still working on it.
    Wait,
    /// Run `command` on the machine it names.
    RunCommand,
    /// Let this machine, the control plane, serve private addresses
    /// (ADR-115 D2): one click in the console, or `command`.
    ServePrivately,
}

/// What fixes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReachAction {
    pub kind: ActionKind,
    pub label: String,
    /// A console path, when there is a page for it.
    pub href: Option<String>,
    /// A command to run, when that is the fix.
    pub command: Option<String>,
}

impl ReachAction {
    pub fn new(kind: ActionKind, label: impl Into<String>) -> Self {
        Self {
            kind,
            label: label.into(),
            href: None,
            command: None,
        }
    }

    pub fn with_href(mut self, href: impl Into<String>) -> Self {
        self.href = Some(href.into());
        self
    }

    pub fn with_command(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }
}

/// What a finding on an address is about (ADR 070 D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingKind {
    /// HTTPS only was chosen for a tunnel address, but plain HTTP still
    /// answers with the app: a rule is missing or could not be created.
    PlainHttpServed,
    /// A tunnel address with no recorded choice answers plain HTTP.
    PlainHttpNotChosen,
    /// The user chose to serve plain HTTP on the address: a note, not a
    /// problem.
    PlainHttpAllowed,
    /// The certificate Temps serves for the address expires within days and
    /// its last renewal failed.
    CertificateExpiring,
}

/// How much a finding matters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum FindingLevel {
    /// Worth knowing; not a problem. It may still offer an `action`.
    Info,
    /// Something to fix, with `action`.
    Warning,
}

/// Something about an address that visitors can still reach.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ReachFinding {
    pub kind: FindingKind,
    pub level: FindingLevel,
    pub message: String,
    pub action: Option<ReachAction>,
}

/// One address of an environment and whether its audience can reach it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct AddressReachability {
    #[schema(example = "myapp.example.com")]
    pub address: String,
    pub audience: Audience,
    pub source: AddressSource,
    /// The custom domain row, for a custom domain.
    pub custom_domain_id: Option<i32>,
    /// How traffic gets in: `tunnel:<name>`, `direct:<node>`,
    /// `direct:control-plane`, or `private:<node>` for a worker's private
    /// listener. `None` while nothing does.
    // Also `cdn:cloudflare`, `cdn:bunny` or `forwarded` when `forward_check`
    // finds Temps answering behind what the address resolves to.
    #[schema(example = "tunnel:homelab")]
    pub way_in: Option<String>,
    pub state: ReachState,
    #[schema(example = "No DNS record for myapp.example.com exists yet.")]
    pub reason: String,
    pub action: Option<ReachAction>,
    /// For a private address: the network it is reachable from, `Tailscale`
    /// or the range (ADR 064 D7).
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(example = "Tailscale")]
    pub network: Option<String>,
    /// ADR 068 D4: no way in was ever set up for it -- it is local-only,
    /// for an audience routing does not serve, not deployed, or the
    /// generated host with no DNS record and no tunnel covering it. A way
    /// in that was set up and broke is `false`, so an outage is never read
    /// as "nothing to check". Not part of the API.
    #[serde(skip)]
    pub nothing_set_up: bool,
    /// What the check noticed on an address that is reachable anyway
    /// (ADR 070 D4). A `warning` is a problem and is also said in
    /// `reason`; an `info` note is not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReachFinding>,
    /// Set when every DNS answer is a private (RFC 1918, IPv6
    /// unique-local) or carrier-grade NAT address, for an address that is
    /// not served on a private way in: the ranges those answers fall in.
    /// It describes the answers, not who can connect: the lookup checks no
    /// client's route and no listener, so the state stays `unknown`.
    /// `None` when any answer is public, and for every other verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_dns: Option<PrivateDns>,
    /// What opening it from this server found, for an address that is not
    /// known to be open from the internet. `None` for every other address.
    /// `state` stays about the people the address is for: an address for
    /// everyone that opens only on this server's network is not
    /// `reachable` there, and is here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub internal: Option<InternalReach>,
    /// Who can open it, as far as Temps checked: `internet` for a reachable
    /// public or signed-in address, `network` for a reachable private one
    /// and for one Temps opened on this server's network, `this_computer`
    /// for one that opens only on the computer Temps runs on. `None` when it
    /// is not known to open for anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extent: Option<ReachExtent>,
    /// When it stopped being open from the internet, for an address that
    /// was and that DNS now points inside a network. It may open there
    /// (`internal`), and is still a break for its visitors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub lost_internet_at: Option<UtcDateTime>,
}

impl AddressReachability {
    /// [`Self::extent`], worked out from what the checks found.
    pub fn reach_extent(&self) -> Option<ReachExtent> {
        if self.state == ReachState::Reachable {
            return Some(if self.audience.is_private() {
                ReachExtent::Network
            } else {
                ReachExtent::Internet
            });
        }
        self.internal
            .as_ref()
            .filter(|internal| internal.state == InternalState::Reachable)
            .and_then(|internal| internal.extent)
    }
}

/// What opening an address from this server found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum InternalState {
    /// The app answered at `url`.
    Reachable,
    /// The app did not answer there; `reason` says what happened.
    NotReachable,
    /// Temps did not try, or could not tell: the address is not this
    /// server's, or a rule refused the check.
    NotChecked,
}

/// An address opened from this server, the way a visitor on its network
/// would: its DNS answer, the listener, the certificate and the app's own
/// answer. It does not say whether another network or a VPN client gets in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct InternalReach {
    pub state: InternalState,
    /// Who an address like it is for: `network` or `this_computer`. `None`
    /// when it is not an address of this server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extent: Option<ReachExtent>,
    /// The URL it opened at, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(example = "http://myapp.example.internal:8080/")]
    pub url: Option<String>,
    pub reason: String,
    /// What fixes it, when it did not open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ReachAction>,
}

/// The private ranges an address's DNS answers fall in, when every answer
/// is private: what the console names the address by.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PrivateDns {
    /// Each range the answers fall in, once, in the order first seen.
    #[schema(example = json!(["10.0.0.0/8"]))]
    pub ranges: Vec<String>,
}

/// Everything about one environment's addresses.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct EnvironmentReachability {
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    /// Whether anything is deployed to it.
    pub deployed: bool,
    /// The nodes its containers run on (`control plane` for the local one).
    pub running_on: Vec<String>,
    /// `reachable` when any address is.
    pub state: ReachState,
    /// One line for the header: why nothing reaches it, or where it is.
    pub summary: String,
    pub addresses: Vec<AddressReachability>,
    /// What *Make it reachable* would do, while no address is reachable.
    pub plan: Option<ReachabilityPlan>,
    /// The address every surface means by "the app's address" (ADR 068
    /// D4); `None` while no address is reachable.
    pub primary_address: Option<temps_core::environment_address::PrimaryAddress>,
}

/// `POST …/reachability/plan`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct PlanRequest {
    #[serde(default)]
    pub audience: Audience,
    /// The hostname to make reachable; Temps suggests one without it.
    pub address: Option<String>,
    /// For `signed_in`: the gate to put in front of it (ADR 065 D7). The
    /// Temps sign-in when absent.
    #[serde(default)]
    pub gate: Option<GateKind>,
    /// For `tailnet_users`: the tailnet logins and tags it admits (ADR 065
    /// D6). At least one; checked and lower-cased.
    #[serde(default)]
    pub principals: Vec<temps_core::tailnet::TailnetPrincipal>,
}

/// One way to make the address reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanOptionKind {
    /// Publish it through a tunnel whose domain covers it.
    ExistingTunnel,
    /// Point Temps-managed DNS at a direct ingress.
    DirectManagedDns,
    /// Create a tunnel with a Cloudflare account Temps already has.
    NewTunnel,
    /// Add a Cloudflare account from a pasted token, then create a tunnel.
    NewTunnelWithToken,
    /// A direct ingress, with a DNS record the user adds.
    DirectManualDns,
    /// A worker's private listener, for people on a private network such
    /// as a tailnet (ADR 064 D5): DNS points at its private address and
    /// the certificate comes through DNS-01.
    PrivateWorker,
    /// The worker's own tailnet name through tailscaled's Serve (ADR 065
    /// D1): `<machine>.<tailnet>.ts.net`, no DNS record, no ACME.
    TailscaleServe,
    /// The app's own name in the tailnet as a Tailscale Service (ADR 065
    /// D1): `<service>.<tailnet>.ts.net`, with the cluster's Tailscale
    /// credential.
    TailscaleService,
    /// A Tailscale Service, after saving a pasted Tailscale OAuth client.
    TailscaleServiceWithCredential,
    /// Turn on a tunnel's environment hosts (ADR 068 D3): every
    /// environment, this one included, gets `<label>.<tunnel domain>`.
    TunnelEnvironmentHosts,
}

impl PlanOptionKind {
    pub fn parse(value: &str) -> Option<Self> {
        [
            PlanOptionKind::ExistingTunnel,
            PlanOptionKind::NewTunnel,
            PlanOptionKind::NewTunnelWithToken,
            PlanOptionKind::DirectManagedDns,
            PlanOptionKind::DirectManualDns,
            PlanOptionKind::PrivateWorker,
            PlanOptionKind::TailscaleServe,
            PlanOptionKind::TailscaleService,
            PlanOptionKind::TailscaleServiceWithCredential,
            PlanOptionKind::TunnelEnvironmentHosts,
        ]
        .into_iter()
        .find(|kind| kind.as_str() == value)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PlanOptionKind::ExistingTunnel => "existing_tunnel",
            PlanOptionKind::DirectManagedDns => "direct_managed_dns",
            PlanOptionKind::NewTunnel => "new_tunnel",
            PlanOptionKind::NewTunnelWithToken => "new_tunnel_with_token",
            PlanOptionKind::DirectManualDns => "direct_manual_dns",
            PlanOptionKind::PrivateWorker => "private_worker",
            PlanOptionKind::TailscaleServe => "tailscale_serve",
            PlanOptionKind::TailscaleService => "tailscale_service",
            PlanOptionKind::TailscaleServiceWithCredential => "tailscale_service_with_credential",
            PlanOptionKind::TunnelEnvironmentHosts => "tunnel_environment_hosts",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    CheckToken,
    SaveDnsProvider,
    ManageDomain,
    CreateTunnel,
    WaitForTunnel,
    AttachDomain,
    RouteHostname,
    SetDnsRecord,
    ShowDnsRecord,
    IssueCertificate,
    WaitForPublication,
    CheckReachability,
    /// Records who an address is for, and for a private one the network
    /// range and the listener that serve it (ADR 064 D5).
    SetAudience,
    /// Uses the Cloudflare Access application covering the address, or
    /// creates one (ADR 065 D9).
    AccessApp,
    /// Declares the worker's Serve entry for the address and waits for its
    /// agent to apply it (ADR 065 D4).
    ConfigureTailscaleServe,
    /// Proves a pasted Tailscale OAuth client's scopes and saves it (ADR 065
    /// D2).
    SaveTailscaleCredential,
    /// Creates the Tailscale Service, or finds this install's own, and
    /// checks its definition and hosts (ADR 065 D4).
    DefineTailscaleService,
    /// Waits for the tailnet admin to approve the worker as the Service's
    /// host; never approves it.
    WaitForServiceApproval,
    /// Turns on the tunnel's environment hosts (ADR 068 D3).
    PublishEnvironmentHosts,
    /// Adds a Cloudflare redirect rule sending plain HTTP on the address to
    /// HTTPS, for that hostname only (ADR 070 D1).
    RedirectToHttps,
    /// Adds a Cloudflare WAF rule refusing the address on ports other than
    /// 80 and 443, for that hostname only (ADR 070 D1).
    StandardPortsOnly,
    /// Records the address's HTTPS-only choice on it, so a re-run keeps it
    /// and the check knows it (ADR 070 D1).
    SetHttpPolicy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlanStep {
    pub kind: StepKind,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct PlanOption {
    pub kind: PlanOptionKind,
    pub title: String,
    pub description: String,
    /// How many things the user does: answer, confirm, create.
    pub actions: u8,
    /// The first option that fits, in the ADR's preference order.
    pub recommended: bool,
    /// How traffic will get in, as in [`AddressReachability::way_in`].
    pub way_in: String,
    pub steps: Vec<PlanStep>,
    /// What the user still has to answer (ADR 058 D8 descriptor form).
    /// `address` is answered with [`ReachabilityPlan::address`] by default.
    pub fields: Vec<SetupField>,
    /// Things worth knowing before choosing it.
    pub warnings: Vec<String>,
    /// Set when the option changes what another choice decided (ADR 058
    /// D9's hostname choice): what it changes, in words. Applying it needs
    /// `confirmed: true`.
    pub confirmation: Option<String>,
    /// Permissions applying it needs on top of `projects:write`.
    pub required_permissions: Vec<String>,
}

/// Why no option fits, and what would make one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PlanBlocked {
    pub reason: String,
    pub action: Option<ReachAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct ReachabilityPlan {
    /// What `apply` names to act on this plan. Plans expire after 15
    /// minutes and are applied once; `None` on the plan attached to
    /// `GET …/reachability`, which is not stored.
    pub plan_id: Option<String>,
    /// A hash of everything the plan depends on: the environment's
    /// addresses and audiences, DNS providers and zones, tunnels with their
    /// domains, `auto_publish` and hostname choices, and workers' ingress
    /// modes. `apply` recomputes it and refuses a plan the cluster has
    /// moved on from.
    pub fingerprint: Option<String>,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<temps_core::DBDateTime>,
    pub audience: Audience,
    /// For `signed_in`: the gate the plan puts in front of the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateKind>,
    /// The address asked for, or the one Temps suggests.
    pub address: Option<String>,
    /// Why the address cannot be used, when it cannot.
    pub address_error: Option<String>,
    /// In the order Temps prefers them; the first is recommended.
    pub options: Vec<PlanOption>,
    /// Set when `options` is empty.
    pub blocked: Option<PlanBlocked>,
    /// For `tailnet_users`: who the address will admit, as the plan was
    /// made for them (ADR 065 D6). Apply sets exactly this list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principals: Vec<temps_core::tailnet::TailnetPrincipal>,
}

/// `GET …/reachability/choices` (ADR 069 D3): which audiences, and which
/// ways in for each, the planner can offer this environment before the user
/// picks one. Advisory: nothing is stored, and `apply` still holds a run to
/// the plan made for the address the user types.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ReachabilityChoices {
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    /// Whether anything is deployed to it.
    pub deployed: bool,
    /// The nodes its containers run on (`control plane` for the local one).
    pub running_on: Vec<String>,
    /// One entry per audience, and per gate for `signed_in`, in the order
    /// the console shows them.
    pub audiences: Vec<AudienceChoice>,
}

/// Whether one audience can work for the environment, and how.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct AudienceChoice {
    pub audience: Audience,
    /// For `signed_in`: the gate this entry is for.
    pub gate: Option<GateKind>,
    /// Whether at least one way in fits.
    pub available: bool,
    /// Why none fits and what would make one, when `available` is false.
    pub blocked: Option<PlanBlocked>,
    /// The address Temps would suggest for it.
    pub suggested_address: Option<String>,
    /// The ways in the planner offers with no address asked for, in the
    /// order it prefers them.
    pub ways_in: Vec<WayInChoice>,
    /// Ways in the planner left out, and why, while the audience is still
    /// available another way.
    pub not_offered: Vec<PlanBlocked>,
}

/// One way in a plan would offer, without its steps and fields.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WayInChoice {
    pub kind: PlanOptionKind,
    pub title: String,
    /// As in [`PlanOption::way_in`].
    pub way_in: String,
    pub recommended: bool,
}

/// `POST …/reachability/apply`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct ApplyRequest {
    /// The plan this acts on, from `POST …/reachability/plan`.
    pub plan_id: String,
    /// Which option of the plan to carry out.
    pub option: PlanOptionKind,
    /// Answers to the option's fields by key. `address`, when given, must be
    /// the plan's; `dns_provider_id` takes a provider id,
    /// `cloudflare_api_token` the token (held in memory for the run, never
    /// stored on it).
    #[serde(default)]
    #[schema(value_type = Object)]
    pub answers: std::collections::BTreeMap<String, serde_json::Value>,
    /// The user saw and accepted the option's `confirmation`.
    #[serde(default)]
    pub confirmed: bool,
}

/// `POST …/reachability/runs/{run_id}/resume`.
#[derive(Debug, Clone, Default, Deserialize, ToSchema)]
pub struct ResumeRequest {
    /// `cloudflare_api_token`, when the run had not saved the account yet.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub answers: std::collections::BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    Running,
    /// Done, and the address is reachable.
    Succeeded,
    /// Everything was created, but the address is not reachable yet.
    Waiting,
    /// A step failed; what the run created was undone.
    Failed,
    /// The server stopped during the run, and what it had started is
    /// accounted for: resume it or undo it.
    Interrupted,
    /// The server stopped during the run; Temps is looking up what its
    /// unfinished steps made before it can be resumed or undone.
    Recovering,
    /// A record this run changes was changed by someone else meanwhile
    /// (ADR 064 D4): nothing touches it until a user decides.
    Conflict,
    Undoing,
    /// Undo stopped at a record someone else changed after this run wrote
    /// it: skip it or restore it anyway.
    UndoPaused,
    Undone,
}

impl RunState {
    pub fn as_str(self) -> &'static str {
        match self {
            RunState::Running => "running",
            RunState::Succeeded => "succeeded",
            RunState::Waiting => "waiting",
            RunState::Failed => "failed",
            RunState::Interrupted => "interrupted",
            RunState::Recovering => "recovering",
            RunState::Conflict => "conflict",
            RunState::Undoing => "undoing",
            RunState::UndoPaused => "undo_paused",
            RunState::Undone => "undone",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value {
            "running" => RunState::Running,
            "succeeded" => RunState::Succeeded,
            "waiting" => RunState::Waiting,
            "failed" => RunState::Failed,
            "undoing" => RunState::Undoing,
            "undone" => RunState::Undone,
            "interrupted" => RunState::Interrupted,
            "conflict" => RunState::Conflict,
            "undo_paused" => RunState::UndoPaused,
            // Unknown reads as needing recovery, never as finished.
            _ => RunState::Recovering,
        }
    }

    /// Whether the run is still doing something.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            RunState::Running | RunState::Undoing | RunState::Recovering
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStepStatus {
    Pending,
    Running,
    Done,
    Failed,
    /// Not needed: what it makes was already there.
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct RunStep {
    pub kind: StepKind,
    pub label: String,
    pub status: RunStepStatus,
    pub detail: Option<String>,
}

/// A hostname's ADR 058 D9 choice before a run changed it, so undo puts it
/// back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum PreviousChoice {
    /// No choice: automatic selection.
    Automatic,
    /// Kept off tunnels.
    Off,
    Tunnel {
        connector_id: i32,
    },
}

impl PreviousChoice {
    pub fn from_choice(choice: Option<Option<i32>>) -> Self {
        match choice {
            None => PreviousChoice::Automatic,
            Some(None) => PreviousChoice::Off,
            Some(Some(connector_id)) => PreviousChoice::Tunnel { connector_id },
        }
    }

    /// The choice as `hostname_choice` returns it: the inverse of
    /// [`PreviousChoice::from_choice`].
    pub fn as_choice(&self) -> Option<Option<i32>> {
        match self {
            PreviousChoice::Automatic => None,
            PreviousChoice::Off => Some(None),
            PreviousChoice::Tunnel { connector_id } => Some(Some(*connector_id)),
        }
    }
}

/// A DNS record as the provider had it when Temps read it: what a run
/// compares with before it writes, and what undo puts back (ADR 064 D4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct DnsRecordState {
    pub provider_id: i32,
    /// The record's name within its zone (`myapp`, `@`).
    #[serde(default)]
    pub label: String,
    pub record_id: Option<String>,
    /// `A` or `AAAA`.
    pub record_type: String,
    pub content: String,
    /// When the provider says it last changed.
    pub modified_on: Option<String>,
    /// This install's signed ownership marker covers it.
    #[serde(default)]
    pub managed: bool,
    /// The run whose marker it carries.
    #[serde(default)]
    pub run_id: Option<i32>,
    /// Whether the provider proxies it, when read: what undo puts back
    /// with the content. `None` in records read before this was kept.
    /// Journal state for undo, not part of the API schema.
    #[serde(default)]
    #[schema(ignore)]
    pub proxied: Option<bool>,
    /// The run whose DNS-only or proxied write this is, when its marker
    /// covers it except for the proxy flag, toggled at the provider since:
    /// that run can take it back to undo it. Read live by undo, not part
    /// of the API schema.
    #[serde(default)]
    #[schema(ignore)]
    pub proxy_toggled_run_id: Option<i32>,
}

impl DnsRecordState {
    /// The same record, unchanged: provider, id, type, content and
    /// modification time.
    pub fn unchanged_from(&self, other: &DnsRecordState) -> bool {
        self.provider_id == other.provider_id
            && self.record_id == other.record_id
            && self.record_type == other.record_type
            && self.content == other.content
            && self.modified_on == other.modified_on
    }

    pub fn describe(&self) -> String {
        format!("{} {}", self.record_type, self.content)
    }
}

/// What a plan saw at a hostname it would write a record for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PlannedRecord {
    /// No record of that type.
    #[default]
    Absent,
    Present {
        record: DnsRecordState,
    },
    /// The provider could not be read when planning.
    Unknown,
}

/// Something a run made, so undo removes exactly that.
// The `AddressAudience` variant carries two full audiences (gate and
// tailnet fields). Journal entries are a handful per run and are stored as
// JSON, never held in bulk, so the size difference costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RunResource {
    DnsProvider {
        id: i32,
        name: String,
    },
    ManagedDomain {
        provider_id: i32,
        domain: String,
    },
    /// An existing managed domain whose automatic DNS the run turned on.
    AutoManageEnabled {
        provider_id: i32,
        domain: String,
    },
    Connector {
        id: i32,
        name: String,
    },
    CustomDomain {
        id: i32,
        domain: String,
    },
    HostnameChoice {
        hostname: String,
        connector_id: i32,
        previous: PreviousChoice,
    },
    /// A record the run created: undo removes it only while it still holds
    /// `content` with this run's marker.
    DnsRecord {
        hostname: String,
        label: String,
        /// `A` or `AAAA`.
        record_type: String,
        /// What the run wrote; absent on runs recorded before it was kept.
        #[serde(default)]
        content: Option<String>,
    },
    /// An existing record the run changed: undo puts `before` back while
    /// it still holds `after` with this run's marker.
    DnsChange {
        hostname: String,
        label: String,
        record_type: String,
        before: DnsRecordState,
        after: String,
    },
    /// An address whose audience the run set: undo puts `before` back.
    AddressAudience {
        hostname: String,
        before: AddressAudience,
        after: AddressAudience,
    },
    /// The `domains` row the run created for `domain`. Undo deletes the row
    /// with id `domain_id` and nothing else, so a row created later under
    /// any spelling of the name is never removed. `None` only in journals
    /// written before the id was kept; undo then keeps the row, since a name
    /// alone cannot prove which row the run made.
    Certificate {
        domain: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        domain_id: Option<i32>,
    },
    /// A Cloudflare Access application the run created (ADR 065 D9). Undo
    /// deletes it only while its domain is still `hostname`, and asks
    /// first when its policies no longer match `policies`.
    AccessApp {
        provider_id: i32,
        id: String,
        name: String,
        hostname: String,
        aud: String,
        /// The policies' fingerprint when the run created it.
        policies: String,
    },
    /// This run's reference to a worker's Serve entry (ADR 065 D4). Undo
    /// drops the reference; the entry goes with its last one.
    TailscaleServe {
        node_id: i32,
        node_name: String,
        address_id: String,
        hostname: String,
        entry_id: i32,
        /// This run created the entry, rather than finding it.
        created: bool,
    },
    /// A Tailscale OAuth client the run saved (ADR 065 D2).
    TailscaleCredential {
        id: i32,
        name: String,
    },
    /// A Tailscale Service the run created or found (ADR 065 D4). Undo
    /// deletes it only once nothing uses it, and only when a person
    /// confirms.
    TailscaleService {
        /// The tailnet's MagicDNS suffix, for the Service's lock and messages.
        tailnet: String,
        /// `svc:myapp`.
        name: String,
        /// This run created it (`created`), rather than finding it.
        created: bool,
        /// The run whose marker it carries.
        creator_run_id: i32,
        /// As read back once the step was done, with its addresses.
        definition: ServiceDefinition,
    },
    /// A tunnel whose environment hosts the run turned on (ADR 068 D3):
    /// undo turns them off, which withdraws every host it generated.
    EnvironmentHosts {
        connector_id: i32,
        name: String,
    },
    /// A Cloudflare rule the run added for its hostname (ADR 070). Undo
    /// deletes it only while it still holds `expression`.
    EdgeRule {
        hostname: String,
        purpose: EdgeRulePurpose,
        /// The DNS provider whose token added it.
        provider_id: i32,
        zone: String,
        zone_id: String,
        ruleset_id: String,
        rule_id: String,
        expression: String,
    },
    /// The address's HTTPS-only choice the run recorded (ADR 070): undo
    /// puts `before` back while it still holds `after`.
    HttpPolicy {
        hostname: String,
        before: Option<HttpPolicy>,
        after: HttpPolicy,
    },
}

/// The Cloudflare Access application in front of a signed-in address
/// (ADR 065 D9): its JWTs carry `aud`, from the team of `provider_id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AccessBinding {
    pub provider_id: i32,
    pub app_id: String,
    pub aud: String,
}

/// [`AddressAudience::who`]: the audience; for a signed-in address its
/// gate, its list, and the Access application `(provider, app id)`; and
/// for a `tailnet_users` one the logins and tags it admits.
pub type Who = (
    Audience,
    Option<GateKind>,
    Option<GateAllowList>,
    Option<(i32, String)>,
    Vec<temps_core::tailnet::TailnetPrincipal>,
);

/// Who one address is for, with what bounds a private one (ADR 064 D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
pub struct AddressAudience {
    pub audience: Audience,
    /// For `private`: the network range a visitor must come from.
    #[serde(default)]
    pub network_range: Option<String>,
    /// For `private`: the worker whose private listener serves it.
    #[serde(default)]
    pub private_node_id: Option<i32>,
    /// For `private`: that listener's address, which DNS points at and the
    /// inside check dials.
    #[serde(default)]
    pub private_listener: Option<String>,
    /// For `signed_in`: the gate in front of it (ADR 065 D7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateKind>,
    /// For `signed_in` with the Temps gate: the teams and users that may
    /// sign in. `None` admits everyone with access to the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_allow: Option<GateAllowList>,
    /// For `signed_in` with Cloudflare Access: the application in front of
    /// it (ADR 065 D9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_access: Option<AccessBinding>,
    /// For `private`: how it is served (ADR 065 D1), `tailscale_serve` or
    /// `tailscale_service`. `None` is phase 2's listener, so runs journaled
    /// before this column compare equal to what they set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_via: Option<String>,
    /// For `tailscale_service`: the `svc:` name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_service: Option<String>,
    /// For `tailnet_users`: who it admits (ADR 065 D6), normalized. Undo
    /// puts the earlier list back with the audience.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub principals: Vec<temps_core::tailnet::TailnetPrincipal>,
}

impl AddressAudience {
    pub fn public() -> Self {
        Self::default()
    }

    /// For people who sign in through `gate`, optionally only `allow`.
    pub fn signed_in(gate: GateKind, allow: Option<GateAllowList>) -> Self {
        Self {
            audience: Audience::SignedIn,
            gate: Some(gate),
            gate_allow: allow
                .map(GateAllowList::normalized)
                .filter(|list| !list.is_empty() && gate == GateKind::Temps),
            ..Self::default()
        }
    }

    /// Who may open the address, as a comparable value: the audience, for
    /// a signed-in one its gate and list, and for a `tailnet_users` one who
    /// it admits. Changing it is the sensitive action (ADR 064 Security,
    /// ADR 065 D6, D7), and for a signed-in address it revokes the
    /// address's gate sessions (D8).
    pub fn who(&self) -> Who {
        if self.audience == Audience::TailnetUsers {
            let mut principals = self.principals.clone();
            principals.sort();
            principals.dedup();
            return (self.audience, None, None, None, principals);
        }
        if self.audience != Audience::SignedIn {
            return (self.audience, None, None, None, Vec::new());
        }
        let gate = self.gate.unwrap_or_default();
        (
            self.audience,
            Some(gate),
            self.gate_allow
                .clone()
                .map(GateAllowList::normalized)
                .filter(|list| !list.is_empty()),
            // Which Access app decides who gets in is part of who it is for.
            self.gate_access
                .as_ref()
                .filter(|_| gate == GateKind::CloudflareAccess)
                .map(|access| (access.provider_id, access.app_id.clone())),
            Vec::new(),
        )
    }

    /// The value a step-up prompt names (`signed_in`, or
    /// `signed_in:cloudflare_access`, `signed_in:temps+list`).
    pub fn who_label(&self) -> String {
        match self.who() {
            (audience, None, ..) => audience.as_str().to_string(),
            (audience, Some(gate), None, ..) => format!("{}:{}", audience.as_str(), gate.as_str()),
            (audience, Some(gate), Some(_), ..) => {
                format!("{}:{}+list", audience.as_str(), gate.as_str())
            }
        }
    }

    /// Served through tailscaled (ADR 065 D1), not a listener.
    pub fn on_tailscale(&self) -> bool {
        self.audience.is_private()
            && self.private_via.as_deref().is_some_and(|via| {
                via == temps_entities::audience::via::TAILSCALE_SERVE
                    || via == temps_entities::audience::via::TAILSCALE_SERVICE
            })
    }

    pub fn describe(&self) -> String {
        match (self.audience, &self.network_range) {
            (Audience::Private, _) if self.on_tailscale() => "private to your tailnet".to_string(),
            (Audience::Private, Some(range)) => format!("private to {range}"),
            (Audience::Private, None) => "private".to_string(),
            (Audience::Public, _) => "public".to_string(),
            (Audience::SignedIn, _) => match (self.gate.unwrap_or_default(), &self.gate_allow) {
                (GateKind::CloudflareAccess, _) => {
                    "for people Cloudflare Access lets in".to_string()
                }
                (GateKind::Temps, Some(list)) if !list.is_empty() => {
                    "for listed people who sign in to Temps".to_string()
                }
                (GateKind::Temps, _) => {
                    "for people who sign in to Temps with access to the project".to_string()
                }
                (GateKind::Unsupported, _) => {
                    "behind a gate set by a newer version of Temps".to_string()
                }
            },
            (Audience::TailnetUsers, _) => match self.principals.len() {
                1 => format!("only for {}", self.principals[0].value),
                n => format!("only for {n} tailnet users and tags"),
            },
            (Audience::Unsupported, _) => "set by a newer version of Temps".to_string(),
        }
    }
}

impl RunResource {
    pub fn describe(&self) -> String {
        match self {
            RunResource::DnsProvider { name, .. } => format!("Cloudflare account {name}"),
            RunResource::ManagedDomain { domain, .. } => format!("Managed domain {domain}"),
            RunResource::AutoManageEnabled { domain, .. } => {
                format!("Automatic DNS for {domain}")
            }
            RunResource::Connector { name, .. } => format!("Tunnel {name}"),
            RunResource::CustomDomain { domain, .. } => format!("Domain {domain} on the project"),
            RunResource::HostnameChoice { hostname, previous, .. } => match previous {
                PreviousChoice::Automatic => format!("Publishing {hostname} through the tunnel"),
                _ => format!("Routing {hostname} through the tunnel (its earlier choice is restored on undo)"),
            },
            RunResource::DnsRecord { hostname, .. } => format!("DNS record for {hostname}"),
            RunResource::DnsChange {
                hostname, before, ..
            } => format!(
                "DNS record for {hostname} (was {}; put back on undo)",
                before.describe()
            ),
            RunResource::AddressAudience {
                hostname, before, after,
            } => format!(
                "{hostname} made {} (was {})",
                after.describe(),
                before.describe()
            ),
            RunResource::Certificate { domain, .. } => format!("Certificate for {domain}"),
            RunResource::AccessApp { name, hostname, .. } => {
                format!("Cloudflare Access app {name} for {hostname}")
            }
            RunResource::TailscaleServe {
                node_name, hostname, ..
            } => format!("{node_name} serving {hostname} through Tailscale Serve"),
            RunResource::TailscaleCredential { name, .. } => {
                format!("Tailscale OAuth client {name}")
            }
            RunResource::TailscaleService { name, tailnet, .. } => {
                format!("Tailscale Service `{name}` in {tailnet}")
            }
            RunResource::EnvironmentHosts { name, .. } => {
                format!("Environment addresses through tunnel {name}")
            }
            RunResource::EdgeRule {
                hostname, purpose, ..
            } => purpose.describe(hostname),
            RunResource::HttpPolicy {
                hostname, after, ..
            } => format!("{} for {hostname}", after.describe()),
        }
    }
}

/// What a run set out to create, with what finds it again (ADR 064 D4):
/// written to the journal before the call that creates it.
// The `AddressAudience` variant carries two full audiences (gate and
// tailnet fields). Journal entries are a handful per run and are stored as
// JSON, never held in bulk, so the size difference costs nothing.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Intent {
    /// Found by its name, which the run picks before creating it.
    DnsProvider {
        name: String,
    },
    ManagedDomain {
        provider_id: i32,
        domain: String,
    },
    AutoManageEnabled {
        provider_id: i32,
        domain: String,
    },
    /// Found by its name; Cloudflare's tunnel is `temps-<name>-<install>`.
    Connector {
        name: String,
    },
    CustomDomain {
        domain: String,
        environment_id: i32,
    },
    HostnameChoice {
        hostname: String,
        connector_id: i32,
        previous: PreviousChoice,
    },
    /// Found by its ADR 031 ownership marker: controller `reachability`,
    /// this project and environment.
    DnsRecord {
        hostname: String,
        label: String,
        record_type: String,
    },
    /// Changes the existing record from `before` (read just before the
    /// write) to `after`, stamped with this run's marker.
    DnsChange {
        hostname: String,
        label: String,
        record_type: String,
        before: DnsRecordState,
        after: String,
    },
    /// Found by the address row's current audience.
    AddressAudience {
        hostname: String,
        before: AddressAudience,
        after: AddressAudience,
    },
    Certificate {
        domain: String,
    },
    /// Found by its name, which the run picks before creating it, and its
    /// domain (ADR 065 D9).
    AccessApp {
        provider_id: i32,
        name: String,
        hostname: String,
    },
    /// Found by the `tailnet_serve_entries` row and this run's reference to
    /// it (ADR 065 D4); the step is done only on the agent's report.
    TailscaleServe {
        node_id: i32,
        node_name: String,
        address_id: String,
        hostname: String,
        /// The `svc:` name, for a Service.
        #[serde(default)]
        service: Option<String>,
    },
    /// Found by its Temps row's name.
    TailscaleCredential {
        name: String,
    },
    /// Found by `GET …/services/{name}` and the marker in its `comment`.
    TailscaleService {
        tailnet: String,
        name: String,
        /// `temps:<install>:<this run>`.
        marker: String,
    },
    /// Found by the connector's `environment_hosts` flag.
    EnvironmentHosts {
        connector_id: i32,
        name: String,
    },
    /// Found by its Cloudflare `ref`, `temps-<install>-run<id>-<purpose>`,
    /// in the phase's rules of the hostname's zone (ADR 070 D2).
    EdgeRule {
        hostname: String,
        purpose: EdgeRulePurpose,
        /// The tunnel the hostname goes through, whose DNS provider's token
        /// adds the rule.
        #[serde(default)]
        connector_id: Option<i32>,
    },
    /// Found by the address row's current choice.
    HttpPolicy {
        hostname: String,
        before: Option<HttpPolicy>,
        after: HttpPolicy,
    },
}

/// Whether a lookup that misses proves the resource absent (ADR 064 D4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupAuthority {
    /// Temps' own rows, read after the step's transaction ended.
    Immediate,
    /// A provider resource, or one that spans a provider and a row: a miss
    /// counts only once `timeout` (the create request's own) plus `settle`
    /// has passed since the step was journaled, and a second miss at least
    /// `settle` after the first confirms it. Cloudflare documents no
    /// read-after-write guarantee for listing DNS records by name and type
    /// or tunnels by name, so both follow this rule.
    Settled {
        timeout: std::time::Duration,
        settle: std::time::Duration,
    },
}

impl Intent {
    pub fn authority(&self) -> LookupAuthority {
        use std::time::Duration;
        match self {
            // Cloudflare documents no read-after-write guarantee for listing
            // Access applications either.
            Intent::DnsRecord { .. }
            | Intent::DnsChange { .. }
            | Intent::AccessApp { .. }
            | Intent::EdgeRule { .. } => LookupAuthority::Settled {
                timeout: Duration::from_secs(30),
                settle: Duration::from_secs(30),
            },
            // Tailscale documents no read-after-write guarantee for a
            // Service either (ADR 065 D4: two misses, as Cloudflare DNS).
            Intent::TailscaleService { .. } => LookupAuthority::Settled {
                timeout: Duration::from_secs(20),
                settle: Duration::from_secs(30),
            },
            // A tunnel is found by its Temps row, which is committed
            // before Temps asks Cloudflare for anything: a create refused
            // before the row made nothing at Cloudflare, and one that got
            // further leaves the row (CreateError::Saved). Cloudflare's own
            // list by name is never what the run relies on.
            _ => LookupAuthority::Immediate,
        }
    }

    /// What a person checks by hand when the lookup cannot tell.
    pub fn check_by_hand(&self) -> String {
        match self {
            Intent::Connector { name } => format!(
                "Check whether a tunnel named `temps-{name}-…` exists in Cloudflare (Zero \
                 Trust → Networks → Tunnels)."
            ),
            Intent::DnsRecord {
                hostname,
                record_type,
                ..
            }
            | Intent::DnsChange {
                hostname,
                record_type,
                ..
            } => format!("Check the {record_type} record for `{hostname}` at your DNS provider."),
            Intent::AccessApp { name, hostname, .. } => format!(
                "Check whether an Access application named `{name}` for `{hostname}` exists in \
                 Cloudflare (Zero Trust → Access → Applications)."
            ),
            Intent::TailscaleService { name, .. } => format!(
                "Check whether `{name}` exists at login.tailscale.com/admin/services, and what its \
                 comment says."
            ),
            Intent::EdgeRule {
                hostname, purpose, ..
            } => format!(
                "Check whether the zone of `{hostname}` has a rule whose description starts with \
                 `temps-` and names this run, in Cloudflare ({}).",
                match purpose {
                    EdgeRulePurpose::HttpsRedirect => "Rules → Redirect Rules",
                    EdgeRulePurpose::StandardPorts => "Security → WAF → Custom rules",
                }
            ),
            other => format!("Check whether {} exists.", other.describe()),
        }
    }

    /// The idempotency key: the same for every attempt of the step.
    pub fn key(&self, run_id: i32) -> String {
        let what = match self {
            Intent::DnsProvider { name } => format!("dns_provider/{name}"),
            Intent::ManagedDomain {
                provider_id,
                domain,
            } => {
                format!("managed_domain/{provider_id}/{domain}")
            }
            Intent::AutoManageEnabled {
                provider_id,
                domain,
            } => {
                format!("auto_manage/{provider_id}/{domain}")
            }
            Intent::Connector { name } => format!("connector/{name}"),
            Intent::CustomDomain {
                domain,
                environment_id,
            } => {
                format!("custom_domain/{environment_id}/{domain}")
            }
            Intent::HostnameChoice { hostname, .. } => format!("hostname_choice/{hostname}"),
            Intent::DnsRecord {
                hostname,
                record_type,
                ..
            }
            | Intent::DnsChange {
                hostname,
                record_type,
                ..
            } => {
                format!("dns_record/{hostname}/{record_type}")
            }
            Intent::AddressAudience { hostname, .. } => format!("audience/{hostname}"),
            Intent::Certificate { domain } => format!("certificate/{domain}"),
            Intent::AccessApp {
                provider_id,
                hostname,
                ..
            } => format!("access_app/{provider_id}/{hostname}"),
            Intent::TailscaleServe {
                node_id,
                address_id,
                ..
            } => format!("tailscale_serve/{node_id}/{address_id}"),
            Intent::TailscaleCredential { name } => format!("tailscale_credential/{name}"),
            Intent::TailscaleService { tailnet, name, .. } => {
                format!("tailscale_service/{tailnet}/{name}")
            }
            Intent::EnvironmentHosts { connector_id, .. } => {
                format!("environment_hosts/{connector_id}")
            }
            Intent::HttpPolicy { hostname, .. } => format!("http_policy/{hostname}"),
            Intent::EdgeRule {
                hostname, purpose, ..
            } => format!(
                "edge_rule/{hostname}/{}",
                match purpose {
                    EdgeRulePurpose::HttpsRedirect => "https_redirect",
                    EdgeRulePurpose::StandardPorts => "standard_ports",
                }
            ),
        };
        format!("run-{run_id}/{what}")
    }

    pub fn describe(&self) -> String {
        match self {
            Intent::DnsProvider { name } => format!("Cloudflare account {name}"),
            Intent::ManagedDomain { domain, .. } => format!("Managed domain {domain}"),
            Intent::AutoManageEnabled { domain, .. } => format!("Automatic DNS for {domain}"),
            Intent::Connector { name } => format!("Tunnel {name}"),
            Intent::CustomDomain { domain, .. } => format!("Domain {domain} on the project"),
            Intent::HostnameChoice { hostname, .. } => {
                format!("Publishing {hostname} through the tunnel")
            }
            Intent::DnsRecord { hostname, .. } => format!("DNS record for {hostname}"),
            Intent::DnsChange {
                hostname,
                after,
                record_type,
                ..
            } => format!("{record_type} record for {hostname} set to {after}"),
            Intent::AddressAudience {
                hostname, after, ..
            } => {
                format!("{hostname} made {}", after.describe())
            }
            Intent::Certificate { domain } => format!("Certificate for {domain}"),
            Intent::AccessApp { name, hostname, .. } => {
                format!("Cloudflare Access app {name} for {hostname}")
            }
            Intent::TailscaleServe {
                node_name,
                hostname,
                ..
            } => format!("{node_name} serving {hostname} through Tailscale Serve"),
            Intent::TailscaleCredential { name } => format!("Tailscale OAuth client {name}"),
            Intent::TailscaleService { name, tailnet, .. } => {
                format!("Tailscale Service `{name}` in {tailnet}")
            }
            Intent::EnvironmentHosts { name, .. } => {
                format!("Environment addresses through tunnel {name}")
            }
            Intent::EdgeRule {
                hostname, purpose, ..
            } => purpose.describe(hostname),
            Intent::HttpPolicy {
                hostname, after, ..
            } => format!("{} for {hostname}", after.describe()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    /// Recorded before the call; whether it happened is not known yet.
    Pending,
    /// Created; `resource` says what.
    Done,
    /// A lookup after the call found it was never created, or undo
    /// removed it.
    Absent,
    /// A record the run changes holds a value neither it nor its `before`
    /// had: someone else wrote it. Nothing touches it until a user decides.
    Conflict,
    /// Undo left it in place on purpose and is done with it: Temps cannot
    /// show it is still the one the run created (a certificate record
    /// journaled before its id was kept, or one an import replaced since).
    /// Its [`UndoResult::kept`] says why; nothing retries it.
    Kept,
}

/// A user's answer to a conflict (ADR 064 D4), journaled with the entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Keep the value someone else wrote: the run, or its undo, leaves the
    /// record alone.
    Keep,
    /// Let Temps write it: set it again (a run) or restore what was there
    /// before (undo).
    Overwrite,
}

/// `POST …/reachability/runs/{run_id}/decide`.
#[derive(Debug, Clone, Deserialize, ToSchema)]
pub struct DecideRequest {
    /// The journal entry in conflict.
    pub key: String,
    pub decision: Decision,
}

/// One entry of a run's journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct JournalEntry {
    pub key: String,
    pub intent: Intent,
    pub state: JournalState,
    pub resource: Option<RunResource>,
    #[schema(value_type = String, format = DateTime)]
    pub at: temps_core::DBDateTime,
    /// When the entry was written `pending`, so a lookup knows how long the
    /// call has had.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub pending_since: Option<temps_core::DBDateTime>,
    /// The first lookup that missed; a second one a settle delay later
    /// confirms the miss.
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub first_miss_at: Option<temps_core::DBDateTime>,
    /// Lookups that could not answer, for the backoff.
    #[serde(default)]
    pub failed_lookups: u32,
    #[serde(default)]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub next_lookup_at: Option<temps_core::DBDateTime>,
    /// For a `conflict`: what the record holds now, in words.
    #[serde(default)]
    pub conflict: Option<String>,
    /// The user's answer while the run was going forward.
    #[serde(default)]
    pub decision: Option<Decision>,
    /// The user's answer while undoing: `keep` skips it, `overwrite`
    /// restores what was there before anyway.
    #[serde(default)]
    pub undo_decision: Option<Decision>,
    /// Undo marked this tunnel `deleting` (ADR 064 D4): from here it is
    /// only ever finished, never reverted nor reused.
    #[serde(default)]
    pub deleting: bool,
    /// The provider tunnel id the connector had when it was marked.
    #[serde(default)]
    pub tunnel_id: Option<String>,
    /// A conflict found before the write: Temps wrote nothing, so undo has
    /// nothing to put back for it.
    #[serde(default)]
    pub unwritten: bool,
    /// The Tailscale Service as shown to the user when undo asked whether
    /// to delete it (ADR 065 D4): the delete goes ahead only while a read
    /// made immediately before it still equals this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shown_service: Option<ServiceDefinition>,
}

impl JournalEntry {
    pub fn pending(key: String, intent: Intent, now: temps_core::DBDateTime) -> Self {
        Self {
            key,
            intent,
            state: JournalState::Pending,
            resource: None,
            at: now,
            pending_since: Some(now),
            first_miss_at: None,
            failed_lookups: 0,
            next_lookup_at: None,
            conflict: None,
            decision: None,
            undo_decision: None,
            deleting: false,
            tunnel_id: None,
            unwritten: false,
            shown_service: None,
        }
    }
}

/// What undoing one resource did. Built only through [`UndoResult::done`],
/// [`UndoResult::kept`], [`UndoResult::failed`] and [`UndoResult::of`]: a
/// resource left in place on purpose always carries its reason in `kept`,
/// so the run, the console and the audit never count it as removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct UndoResult {
    pub resource: RunResource,
    pub label: String,
    /// The resource is settled: removed, put back, or kept on purpose.
    pub ok: bool,
    pub error: Option<String>,
    /// Set when undo left the resource in place on purpose, with why and
    /// what the user can do about it; it was not removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<String>,
    /// Keeps struct literals out of other modules: every result goes
    /// through a constructor.
    #[serde(skip)]
    sealed: Sealed,
}

/// Only this module can name it, so only it can build an [`UndoResult`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Sealed;

/// Whether a label tells the user undo left the resource in place, the
/// wording [`UndoResult::kept`] is for.
pub fn label_says_kept(label: &str) -> bool {
    ["Kept ", "Left ", "Leaving ", "Preserved "]
        .iter()
        .any(|word| label.starts_with(word))
}

impl UndoResult {
    /// Removed, or put back as it was.
    pub fn done(resource: RunResource, label: impl Into<String>) -> Self {
        let label = label.into();
        debug_assert!(
            !label_says_kept(&label),
            "`{label}` says it was left in place: use UndoResult::kept with the reason"
        );
        Self {
            resource,
            label,
            ok: true,
            error: None,
            kept: None,
            sealed: Sealed,
        }
    }

    /// Left in place on purpose: settled, never removed, and `why` says why
    /// and what the user can do about it.
    pub fn kept(resource: RunResource, label: impl Into<String>, why: impl Into<String>) -> Self {
        Self {
            resource,
            label: label.into(),
            ok: true,
            error: None,
            kept: Some(why.into()),
            sealed: Sealed,
        }
    }

    /// Not undone: still there, and undo again retries it.
    pub fn failed(
        resource: RunResource,
        label: impl Into<String>,
        error: impl Into<String>,
    ) -> Self {
        let label = label.into();
        debug_assert!(
            !label_says_kept(&label),
            "`{label}` says it was left in place on purpose, but it failed"
        );
        Self {
            resource,
            label,
            ok: false,
            error: Some(error.into()),
            kept: None,
            sealed: Sealed,
        }
    }

    /// [`Self::done`] or [`Self::failed`], as `outcome` went.
    pub fn of(
        resource: RunResource,
        label: impl Into<String>,
        outcome: Result<(), String>,
    ) -> Self {
        match outcome {
            Ok(()) => Self::done(resource, label),
            Err(error) => Self::failed(resource, label, error),
        }
    }
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct RunView {
    pub id: i32,
    pub project_id: Option<i32>,
    pub environment_id: Option<i32>,
    pub audience: Audience,
    pub address: Option<String>,
    pub option: String,
    pub plan_id: Option<String>,
    pub state: RunState,
    pub steps: Vec<RunStep>,
    /// What the run created, oldest first: the journal's `done` entries.
    pub created: Vec<RunResource>,
    /// Every step's resource, written before the call that creates it.
    pub journal: Vec<JournalEntry>,
    pub undo: Vec<UndoResult>,
    /// What went wrong or what is still missing, and what to do.
    pub error: Option<String>,
    /// The address, once it is reachable.
    pub live_url: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created_at: temps_core::DBDateTime,
    #[schema(value_type = String, format = DateTime)]
    pub updated_at: temps_core::DBDateTime,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished_at: Option<temps_core::DBDateTime>,
}

/// A Tailscale Service as the API returns it, with the fields D4 compares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema, Default)]
pub struct ServiceDefinition {
    /// `svc:myapp`.
    pub name: String,
    /// The TailVIPs Tailscale assigned.
    #[serde(default)]
    pub addrs: Vec<String>,
    #[serde(default)]
    pub comment: String,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

/// One device advertising a Service, as the API lists it: a device, no
/// address (D4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ServiceHost {
    /// The stable node id (`nXXXXCNTRL`), matching tailscaled's `Self.ID`.
    pub node_id: Option<String>,
    /// The machine's MagicDNS name or host name.
    pub name: Option<String>,
    /// Whether the tailnet admin approved it; `None` when the answer does not
    /// say.
    pub approved: Option<bool>,
}
