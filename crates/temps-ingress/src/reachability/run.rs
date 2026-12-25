// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A *Make it reachable* run: the plan's steps in order, every resource it
//! creates journaled, and undo of exactly those, newest first (ADR 064 D4).
//!
//! The steps used to run in the browser (`web/src/components/nodes/
//! ingress-setup.ts`); here they survive a closed tab and serve the CLI and
//! AI tools too. The run talks to the rest of Temps only through [`RunOps`],
//! and reports through [`RunSink`] after every change, so the bookkeeping is
//! tested without a database or Cloudflare.
//!
//! Crash safety: before a call that creates something, the run writes a
//! `pending` [`JournalEntry`] whose key ([`Intent::key`]) is enough to find
//! the resource again; after it, `done` with the resource. If the pending
//! write fails, the call is not made. A retry or a resume reuses the key
//! and looks the resource up before creating it again, and so does the
//! service's reconciler for a run Temps stopped in the middle of.
//!
//! - A step that fails undoes what the run created and ends it `failed`,
//!   as the browser flow did.
//! - A step that waits too long (DNS, publication, reachability) ends it
//!   `waiting` with everything kept: nothing is wrong, it is not live yet.
//! - Undo never touches what the run found already there; it is not in the
//!   journal. A hostname choice the run changed is put back as it was.
//!
//! Records someone else may change (ADR 064 D4, third review): before a DNS
//! write the run reads the record and compares it with what the plan saw;
//! changed, it writes nothing and stops in `conflict` naming the new value.
//! A change to an existing record journals the value read just before the
//! write and the value it intends, and stamps the run's id into the record's
//! ownership marker. A lookup that misses proves the resource absent only
//! where the lookup is authoritative ([`LookupAuthority`]); otherwise the
//! entry stays pending and is never created twice. Undo puts a changed
//! record back only while it still holds exactly what this run wrote, and
//! stops at anything it cannot account for: nothing older is undone past
//! it until the user decides ([`decide`]).

use std::net::IpAddr;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::access::{AccessApp, AccessPolicyAnswer};
use super::certificate_check::Listener;
use super::edge_rules::HttpPolicy;
use super::model::{
    AccessBinding, AddressAudience, AddressReachability, Audience, Decision, DnsRecordState,
    Intent, JournalEntry, JournalState, LookupAuthority, PlanOptionKind, PlanStep, PlannedRecord,
    PreviousChoice, ReachState, RunResource, RunState, RunStep, RunStepStatus, StepKind,
    UndoResult,
};
use super::model::{ServiceDefinition, ServiceHost};
use super::plan::NamedId;

/// A managed zone's state under one DNS provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneState {
    pub auto_manage: bool,
    pub verified: bool,
}

/// A tunnel as the run sees it while waiting for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TunnelStatus {
    pub status: String,
    pub last_error: Option<String>,
    /// `(node id, state, ready connections, last error)` per replica.
    pub replicas: Vec<(i32, String, Option<i32>, Option<String>)>,
}

/// The worker a run has serve an address through tailscaled (ADR 065 D4),
/// resolved from the plan when the run starts. The address id is known
/// only once the address is attached, so the step adds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeTarget {
    pub node_id: i32,
    pub node_name: String,
    /// `tailscale_serve` or `tailscale_service`.
    pub via: String,
    /// The `svc:` name, for a Service.
    #[serde(default)]
    pub service: Option<String>,
    /// The tailnet, for a Service's advisory lock.
    #[serde(default)]
    pub tailnet: Option<String>,
}

/// One `tailnet_serve_entries` row a run asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeWish {
    pub target: ServeTarget,
    pub address_id: String,
    pub hostname: String,
    /// The Service's TailVIPs, as the run journaled them, for the agent's
    /// MagicDNS check (ADR 065 D5).
    pub service_addrs: Vec<String>,
}

/// The Tailscale Service a run defines (ADR 065 D4), resolved from the plan
/// when the run starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServicePlan {
    /// `svc:myapp`.
    pub name: String,
    /// The MagicDNS suffix (`example.ts.net`): the Service's lock and the
    /// messages.
    pub tailnet: String,
    /// The worker tag its definition is for.
    pub tag: String,
    /// ADR 031's install id; the marker is `temps:<install>:<this run>`.
    pub install_id: String,
    /// What the plan read at the name; `None` when it was absent.
    pub seen: Option<ServiceDefinition>,
    /// The name a pasted OAuth client is saved under.
    #[serde(default)]
    pub credential_name: String,
}

/// A Serve entry naming a Service, with what identifies its worker in the
/// tailnet (ADR 065 D4): the only hosts that Service may have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceEntryHost {
    pub node_id: i32,
    pub node_name: String,
    pub address_id: String,
    pub hostname: String,
    /// The worker's `Self.ID`, as it last reported it.
    pub tailscale_node_id: Option<String>,
    /// Its `Self.DNSName`.
    pub dns_name: Option<String>,
    pub removing: bool,
}

impl ServiceEntryHost {
    pub(crate) fn hosts(&self, host: &ServiceHost) -> bool {
        host.is(self.tailscale_node_id.as_deref(), self.dns_name.as_deref())
    }
}

/// The Serve entry a worker serves an address with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServingEntry {
    pub address_id: String,
    /// The `svc:` name, for an address at a Service.
    pub service: Option<String>,
}

/// What a confirmed Service delete did (ADR 065 D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceDeletion {
    Deleted,
    /// It was gone already.
    Gone,
    /// A check under the lock no longer held: why it was kept.
    Kept(String),
}

/// The hosts advertising `name` that no Serve entry of `address_id` for it
/// accounts for, by name (ADR 065 D4): never accepted as the new truth.
pub fn unrecorded_hosts(
    hosts: &[ServiceHost],
    entries: &[ServiceEntryHost],
    address_id: Option<&str>,
) -> Vec<String> {
    hosts
        .iter()
        .filter(|host| {
            !entries
                .iter()
                .filter(|e| address_id.is_none_or(|a| e.address_id == a))
                .any(|e| e.hosts(host))
        })
        .map(ServiceHost::short_name)
        .collect()
}

/// Whether the admin approved the worker serving `address_id` as a host of
/// the Service. `None` when it is not a host yet, and when the answer did
/// not give an approval level: neither is "not approved", and telling the
/// admin to approve a worker that may already be approved is wrong.
pub fn worker_approval(
    hosts: &[ServiceHost],
    entries: &[ServiceEntryHost],
    node_id: i32,
    address_id: &str,
) -> Option<bool> {
    let mine = entries
        .iter()
        .find(|e| e.node_id == node_id && e.address_id == address_id)?;
    hosts.iter().find(|host| mine.hosts(host))?.approved
}

/// D4's message for hosts no Temps setup configured.
pub(crate) fn unrecorded_message(service: &str, hosts: &[String]) -> String {
    format!(
        "`{service}` is also advertised by {}, which no Temps setup configured. Someone may \
         have created the same name while Temps did; check it before approving.",
        hosts
            .iter()
            .map(|h| format!("`{h}`"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Whether `addrs` is non-empty and every one is a Tailscale address.
pub(crate) fn tailscale_addrs(addrs: &[String]) -> bool {
    !addrs.is_empty()
        && addrs.iter().all(|a| {
            a.parse::<IpAddr>()
                .is_ok_and(temps_core::tailnet::is_tailscale_ip)
        })
}

/// What claiming a Serve entry found under its advisory lock (ADR 065 D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeClaim {
    /// No row: the run created it, and its `created` reference.
    Created { entry_id: i32 },
    /// The same wish: the run added a `found` reference, nothing else.
    Found { entry_id: i32 },
    /// Another wish holds the slot: what the worker serves now, in words.
    Differs(String),
    /// The row is `removing`: never revived; wait for the agent.
    Removing,
}

/// A Serve entry and what its worker last said about it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ServeEntryStatus {
    pub entry_id: i32,
    pub removing: bool,
    /// `applied`, `conflict` or `error`.
    pub report: Option<String>,
    /// What holds the slot, or the error.
    pub detail: Option<String>,
    pub applied_etag: Option<String>,
    /// The worker's tailscaled problem from its last report, if any.
    pub worker_error: Option<String>,
    /// The node is no longer part of the cluster: no agent will report.
    pub worker_gone: bool,
    /// Funnel is on for the entry's name, or reached its socket.
    pub funnel: bool,
}

/// What dropping a run's reference to a Serve entry left (ADR 065 D4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeRelease {
    /// The run held no reference: nothing to do.
    Gone,
    /// A later setup still references it, so the worker keeps serving the
    /// address through what this run changed: why.
    Kept(String),
    /// Only setups from before this run still reference it: the worker
    /// keeps serving it for them, and what this run changed on the address
    /// is put back as it was. Why.
    Earlier(String),
    /// The agent wrote nothing (it reported `conflict`): the row was
    /// deleted without telling the agent anything.
    Deleted,
    /// The row is `removing`: the agent takes its own handler off.
    Removing,
}

/// Everything a run does to the rest of Temps. A provider's own calls are
/// its own ops trait, reached through [`RunOps::providers`] (ADR-117 D3).
#[async_trait]
pub trait RunOps: Send + Sync {
    /// Finds what `intent` describes, if it exists: how a pending journal
    /// entry is resolved.
    /// What run `run_id` made for `intent`, when Temps' own rows prove it
    /// was that run: a name alone never does, another run or person may have
    /// used it since.
    async fn find(&self, run_id: i32, intent: &Intent) -> Result<Option<RunResource>, String>;
    /// Saves a Cloudflare DNS provider under `name`; returns its id.
    async fn save_dns_provider(
        &self,
        run_id: i32,
        name: &str,
        zone: &str,
        token: &str,
    ) -> Result<i32, String>;
    async fn managed_zone(&self, provider_id: i32, zone: &str)
        -> Result<Option<ZoneState>, String>;
    async fn add_managed_zone(&self, provider_id: i32, zone: &str) -> Result<(), String>;
    async fn set_auto_manage(&self, provider_id: i32, zone: &str, on: bool) -> Result<(), String>;
    async fn verify_zone(&self, provider_id: i32, zone: &str) -> Result<bool, String>;
    async fn tunnel_status(&self, id: i32) -> Result<TunnelStatus, String>;
    /// Marks the connector `id` named `name` `deleting`, so sync never
    /// recreates it; returns its provider tunnel id. `Ok(None)` when it is
    /// gone already.
    async fn mark_tunnel_deleting(&self, id: i32, name: &str) -> Result<Option<String>, String>;
    /// Every hostname connector `id` publishes, or sync would publish
    /// through it now (ADR 058 D9, `auto_publish` included).
    async fn tunnel_hostnames(&self, id: i32) -> Result<Vec<String>, String>;
    /// Removes a `deleting` connector: sync's own records for it, its
    /// tunnel (when it is still `tunnel_id`), its row. Gone already is
    /// done.
    async fn delete_tunnel(&self, id: i32, tunnel_id: Option<&str>) -> Result<(), String>;
    /// The custom domain with this hostname: `(id, environment id)`.
    async fn find_custom_domain(&self, host: &str) -> Result<Option<(i32, i32)>, String>;
    /// Attaches `host`, already `initial` when given: an address a run
    /// makes signed-in is never in the route table without its gate.
    async fn attach_domain(
        &self,
        project_id: i32,
        environment_id: i32,
        host: &str,
        initial: Option<&AddressAudience>,
    ) -> Result<i32, String>;
    /// Detach the custom domain `id` this run attached as `hostname`, only
    /// while it still belongs to the run's project and environment under
    /// that hostname.
    async fn detach_domain(&self, id: i32, hostname: &str) -> Result<DomainDetach, String>;
    /// Why `host` is no longer this run's, when something still answers under
    /// that name: an address of another project or environment, one attached
    /// again since, or anything else that serves a hostname (an environment's
    /// own address, a custom route, a wildcard, a status page...). `None`
    /// when the name is the run's, or nothing has it.
    async fn address_not_ours(
        &self,
        host: &str,
        of_run: &RunAddress,
    ) -> Result<Option<NotOurs>, String>;
    /// See `IngressConnectorService::hostname_choice`.
    async fn hostname_choice(&self, host: &str) -> Result<Option<Option<i32>>, String>;
    /// Chooses the tunnel for `host` only while its choice is still
    /// `expected`, the one the run read: a choice made meanwhile is kept.
    async fn route_hostname(
        &self,
        host: &str,
        connector_id: i32,
        expected: Option<Option<i32>>,
    ) -> Result<(), String>;
    /// Puts a hostname's choice back as it was before the run.
    async fn restore_hostname_choice(
        &self,
        host: &str,
        previous: PreviousChoice,
    ) -> Result<(), String>;
    /// ADR 058 D9's state and detail.
    async fn hostname_state(&self, host: &str) -> Result<(String, String), String>;
    /// The `record_type` record at `host` as its DNS provider has it now.
    async fn read_dns_record(
        &self,
        host: &str,
        record_type: &str,
    ) -> Result<Option<DnsRecordState>, String>;
    /// Creates the record, or changes the one Temps already manages, to
    /// `content`, with `run_id` in its ownership marker. `proxied` sets the
    /// provider's proxy; `None` takes the zone's default. Returns its label.
    async fn write_dns_record(
        &self,
        host: &str,
        record_type: &str,
        content: &str,
        run_id: Option<i32>,
        proxied: Option<bool>,
    ) -> Result<String, WriteError>;
    /// Takes back a record `run_id` wrote whose only change since is its
    /// proxy flag, toggled at the provider: its marker covers it again, so
    /// undo can remove or restore it. The record is not touched.
    async fn reclaim_dns_record(
        &self,
        host: &str,
        record_type: &str,
        run_id: i32,
    ) -> Result<(), String>;
    async fn remove_dns_record(
        &self,
        host: &str,
        label: &str,
        record_type: &str,
    ) -> Result<(), String>;
    /// Whether a certificate `listener` can serve already covers `host`, or
    /// `host` has a record of its own that covers nothing (expired, or not
    /// issued), or neither.
    async fn certificate_state(
        &self,
        host: &str,
        listener: Listener,
    ) -> Result<CertificateState, String>;
    /// Creates the certificate's record, validated by `challenge`
    /// (`http-01` or `dns-01`), and returns its id, which undo deletes by;
    /// issuing it is [`Self::finish_certificate`].
    async fn start_certificate(&self, host: &str, challenge: &str) -> Result<i32, String>;
    /// Issues it over `challenge`: for `dns-01` Temps publishes the
    /// challenge record through the zone's DNS provider, waits until public
    /// resolvers see it, then has it validated and removes it again.
    async fn finish_certificate(
        &self,
        host: &str,
        email: &str,
        challenge: &str,
    ) -> Result<(), String>;
    /// Undo of a certificate record the run created: the row with id
    /// `domain_id` only, and only while it is still the run's and nothing
    /// else answers under `host` (`of_run`, as [`Self::address_not_ours`]),
    /// both checked in the transaction that deletes it. A journal
    /// that never kept the id, or a row that is no longer the run's, is
    /// [`CertificateUndo::Kept`]: settled, never retried.
    async fn delete_certificate(
        &self,
        host: &str,
        domain_id: Option<i32>,
        of_run: &RunAddress,
    ) -> Result<CertificateUndo, String>;
    async fn resolve(&self, host: &str) -> Vec<IpAddr>;
    async fn reachability(&self, host: &str) -> AddressReachability;
    /// Who `host` is for now, on the environment it is attached to.
    async fn address_audience(&self, host: &str) -> Result<Option<AddressAudience>, String>;
    /// Sets who `host` is for (ADR 064 D5), in one transaction with the check
    /// that it is still this run's own address and, with `held`, still for
    /// who the caller last read: a move or a change that commits meanwhile
    /// refuses the write.
    async fn set_address_audience(
        &self,
        host: &str,
        audience: &AddressAudience,
        held: Option<&AddressAudience>,
    ) -> Result<(), String>;
    /// The HTTPS-only choice `host` keeps (ADR 070 D1); `None` when it is
    /// not attached to this run's environment, `Some(None)` when no choice
    /// was ever recorded.
    async fn http_policy(&self, host: &str) -> Result<Option<Option<HttpPolicy>>, String>;
    /// Records the HTTPS-only choice of `host`; `None` forgets it. Refused as
    /// [`Self::set_address_audience`] is, `held` being the choice last read.
    async fn set_http_policy(
        &self,
        host: &str,
        policy: Option<HttpPolicy>,
        held: Option<Option<HttpPolicy>>,
    ) -> Result<(), String>;
    /// Whether connector `id` publishes every environment's host
    /// (ADR 068 D3).
    async fn environment_hosts(&self, connector_id: i32) -> Result<bool, String>;
    /// Turns it on or off; off withdraws every host it generated.
    async fn set_environment_hosts(&self, connector_id: i32, on: bool) -> Result<(), String>;
    async fn sleep(&self, duration: Duration);
    /// The providers whose steps and journal entries this run hands over
    /// (ADR-117 D3), over this same set of effects.
    fn providers(&self) -> Vec<Box<dyn ProviderRun + '_>>;
}

/// A write that failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteError {
    pub message: String,
    /// The provider may have applied it anyway (a timeout, a dropped
    /// connection, a server error); `false` when it refused outright.
    pub maybe_applied: bool,
}

impl WriteError {
    pub fn refused(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            maybe_applied: false,
        }
    }

    pub fn unknown(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            maybe_applied: true,
        }
    }
}

/// How long the backoff waits after `failures` lookups that could not
/// answer: 30 s doubling, at most 15 minutes.
pub fn lookup_backoff(failures: u32) -> Duration {
    let base = 30u64.saturating_mul(1u64 << failures.saturating_sub(1).min(5));
    Duration::from_secs(base.min(15 * 60))
}

/// A provider's part of a run (ADR-117 D3): the steps only it has, and the
/// journal entries they write, which only it can find again and undo. The
/// engine keeps the journal, its order and its rules (ADR 064 D4); a provider
/// step writes to the journal only through [`StepRun`], so it cannot skip the
/// pending entry before a creating call.
#[async_trait]
pub trait ProviderRun: Send + Sync {
    /// Whether steps of `kind` are this provider's.
    fn runs(&self, kind: StepKind) -> bool;
    /// Run one of its steps.
    async fn step(&self, run: &mut dyn StepRun, kind: StepKind) -> Outcome;
    /// Whether journal entries for `intent` are this provider's.
    fn owns(&self, intent: &Intent) -> bool;
    /// Whether `resource` is this provider's.
    fn owns_resource(&self, resource: &RunResource) -> bool;
    /// Find what `intent` made, by the provider's own authority.
    async fn look(&self, run_id: i32, intent: &Intent) -> Result<Found, String>;
    /// Before undo removes `resource`: whether it is still what the run
    /// made. `checked`: the user said to remove it whatever it holds now.
    async fn check_undo(&self, resource: &RunResource, checked: bool) -> UndoCheck;
    /// Remove `resource`.
    async fn remove(&self, resource: &RunResource) -> Result<(), String>;
    /// Where removing `resource` stands when its removal finishes elsewhere
    /// (a worker takes it off its configuration); `None` when removing is
    /// one call, and a pending entry is looked up instead.
    async fn removal(&self, _resource: &RunResource) -> Option<Result<Found, String>> {
        None
    }
    /// What a person decided about one of this provider's entries in
    /// conflict, by its rules; `None` leaves it to the engine's.
    fn decide(
        &self,
        _entry: &mut JournalEntry,
        _decision: Decision,
        _undoing: bool,
    ) -> Option<Result<(), String>> {
        None
    }
    /// What undo waits for while removing `intent` finishes elsewhere.
    fn waiting_for(&self, _intent: &Intent) -> Option<String> {
        None
    }
    /// Whether worker `node_id` still serves `hostname` through this
    /// provider; `None` when the provider has no say in how it is reached.
    async fn serves_on(&self, _node_id: i32, _hostname: &str) -> Result<Option<bool>, String> {
        Ok(None)
    }
    /// Whether the Access app `access` names still signs people in to
    /// `hostname`; `None` when the provider has no say in it.
    async fn signs_in(
        &self,
        _access: &AccessBinding,
        _hostname: &str,
    ) -> Result<Option<bool>, String> {
        Ok(None)
    }
    /// Whether undoing `resource` takes something that may be working away
    /// for good: run `run_id` is the only one still using it.
    async fn last_to_use(&self, _run_id: i32, _resource: &RunResource) -> Result<bool, String> {
        Ok(false)
    }
    /// Whether the address `resource` serves still answers through it, by the
    /// same hostname, though it left this run's environment.
    async fn serves_moved_address(&self, _resource: &RunResource) -> Result<bool, String> {
        Ok(false)
    }
    /// Whether something of this provider's serves `hostname` for a later
    /// setup, one that depends on what run `run_id` changed, and why: undo
    /// then keeps the address and the choices on it, however this run's
    /// own resources were settled (now or by an earlier attempt). Something
    /// set up before `changed_at`, when the run first changed the address,
    /// never counts: undo puts back what it had. Only what serves the run's
    /// own address counts (`address_ids`, or the address as attached to the
    /// run's environment now), never another project's that took the
    /// hostname since.
    async fn serves_address(
        &self,
        _run_id: i32,
        _hostname: &str,
        _changed_at: temps_core::DBDateTime,
        _address_ids: &[String],
    ) -> Result<Option<String>, String> {
        Ok(None)
    }
    /// Undo `resource` wholly, when that is more than a check and a
    /// removal; [`ProviderUndo::Engine`] leaves it to [`Self::check_undo`]
    /// and [`Self::remove`].
    async fn undo(
        &self,
        _entry: &mut JournalEntry,
        _resource: &RunResource,
        _run_id: i32,
        _now: temps_core::DBDateTime,
    ) -> ProviderUndo {
        ProviderUndo::Engine
    }
}

/// Where a provider's own undo of one entry left the undo.
pub enum ProviderUndo {
    /// Not undone here: the engine checks and removes it.
    Engine,
    /// Settled; undo carries on, with what to report (boxed: it is much
    /// larger than a stop).
    Settled(Option<Box<UndoResult>>),
    /// Kept on purpose because something else still uses what it serves:
    /// the address it serves, `hostname`, stays too, with its choices.
    KeptWithAddress {
        result: Box<UndoResult>,
        hostname: String,
    },
    /// Undo stops here.
    Stop(Stop),
    /// The entry changed and is saved before undo stops with `then`;
    /// `unrecorded` says what happened when it cannot be saved.
    RecordThenStop { then: Stop, unrecorded: String },
}

/// What a provider found before undo removes one of its resources.
pub enum UndoCheck {
    /// Still what the run made: remove it.
    Remove,
    /// Already gone: nothing to remove.
    Gone,
    /// No longer the run's to remove, though still there; undo leaves it,
    /// saying why.
    Left(String),
    /// Someone changed it since; undo pauses on it, saying what it is now.
    Changed(String),
    /// It could not be read; undo stops, touching nothing from there on.
    Unreadable(String),
}

/// What a provider step may use of the run (ADR-117 D3).
#[async_trait]
pub trait StepRun: Send {
    fn input(&self) -> &RunInput;
    /// The tunnel an earlier step of this run made or chose.
    fn connector_id(&self) -> Option<i32>;
    /// The journal entry under `key`, as it is now.
    fn entry(&self, key: &str) -> Option<JournalEntry>;
    /// Before a creating call: reuse what an earlier attempt made, else
    /// store a pending entry first.
    async fn begin(&mut self, intent: &Intent) -> Result<Begin, Hold>;
    /// After the call: `Some` what it made, `None` nothing.
    async fn finish(&mut self, key: &str, resource: Option<RunResource>);
    /// After a failed call that may have made something anyway.
    async fn finish_failed(&mut self, intent: &Intent, maybe_applied: bool);
    /// The gate now in front of the address, which attaching it records.
    fn protect_with(&mut self, binding: AccessBinding);
    /// The DNS provider an earlier step of this run saved or chose.
    fn dns_provider_id(&self) -> Option<i32>;
    /// The tunnel this step made, which later steps publish through.
    fn set_connector(&mut self, id: i32);
    /// The run's journal as it is now.
    fn journal(&self) -> &[JournalEntry];
    /// Record `resource` as done under `intent` without a call: what the
    /// step found rather than made.
    async fn record_found(&mut self, intent: &Intent, resource: RunResource);
    /// Replace what the entry under `key` holds with what the step read
    /// back since, and save.
    async fn update_resource(&mut self, key: &str, resource: RunResource);
    /// The private address id of the run's address, from what attached it.
    async fn address_id(&self) -> Result<String, String>;
    fn timing(&self) -> Timing;
    async fn sleep(&self, duration: Duration);
}

#[async_trait]
impl StepRun for Runner<'_> {
    fn input(&self) -> &RunInput {
        self.input
    }

    fn connector_id(&self) -> Option<i32> {
        self.ctx.connector_id
    }

    fn entry(&self, key: &str) -> Option<JournalEntry> {
        self.record.journal.iter().find(|e| e.key == key).cloned()
    }

    async fn begin(&mut self, intent: &Intent) -> Result<Begin, Hold> {
        Runner::begin(self, intent).await
    }

    async fn finish(&mut self, key: &str, resource: Option<RunResource>) {
        Runner::finish(self, key, resource).await
    }

    async fn finish_failed(&mut self, intent: &Intent, maybe_applied: bool) {
        Runner::finish_failed(self, intent, maybe_applied).await
    }

    fn protect_with(&mut self, binding: AccessBinding) {
        self.ctx.access = Some(binding);
    }

    fn dns_provider_id(&self) -> Option<i32> {
        self.ctx.provider_id
    }

    fn set_connector(&mut self, id: i32) {
        self.ctx.connector_id = Some(id);
    }

    fn journal(&self) -> &[JournalEntry] {
        &self.record.journal
    }

    async fn record_found(&mut self, intent: &Intent, resource: RunResource) {
        Runner::record_found(self, intent, resource).await
    }

    async fn update_resource(&mut self, key: &str, resource: RunResource) {
        if let Some(entry) = self.record.journal.iter_mut().find(|e| e.key == key) {
            entry.resource = Some(resource);
        }
        self.save().await;
    }

    async fn address_id(&self) -> Result<String, String> {
        Runner::address_id(self).await
    }

    fn timing(&self) -> Timing {
        self.timing
    }

    async fn sleep(&self, duration: Duration) {
        self.ops.sleep(duration).await
    }
}

/// After this long an entry Temps still cannot resolve is shown with what
/// to check by hand.
pub const CHECK_BY_HAND_AFTER: Duration = Duration::from_secs(60 * 60);

/// Where a run's progress goes after every change.
#[async_trait]
pub trait RunSink: Send + Sync {
    /// `Err` when it could not be stored. Before a creating call that means
    /// the call is not made.
    async fn save(&self, record: &RunRecord) -> Result<(), String>;
}

/// Where undo journals a step before the provider call it depends on.
#[async_trait]
pub trait JournalSink: Send + Sync {
    async fn save_journal(&self, journal: &[JournalEntry]) -> Result<(), String>;
}

/// Journals through a [`RunSink`], for undo inside a run.
struct RecordJournal<'a> {
    sink: &'a dyn RunSink,
    record: tokio::sync::Mutex<RunRecord>,
}

#[async_trait]
impl JournalSink for RecordJournal<'_> {
    async fn save_journal(&self, journal: &[JournalEntry]) -> Result<(), String> {
        let mut record = self.record.lock().await;
        record.journal = journal.to_vec();
        self.sink.save(&record).await
    }
}

/// How long the run waits for what happens elsewhere.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub poll: Duration,
    /// For a new tunnel's worker to connect (the browser flow's 3 minutes).
    pub connect: Duration,
    /// For the reconciler to publish a hostname; it runs every 60 s.
    pub publish: Duration,
    /// For a DNS record the user adds.
    pub dns: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(2),
            connect: Duration::from_secs(180),
            publish: Duration::from_secs(90),
            dns: Duration::from_secs(600),
        }
    }
}

/// A new tunnel the run creates.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewTunnel {
    /// `None` until the run saves the pasted token as a provider.
    pub provider_id: Option<i32>,
    /// The name the pasted token's provider is saved under, picked unused
    /// when the run starts so a lookup finds it again.
    #[serde(default)]
    pub provider_name: String,
    pub zone: String,
    pub domain: String,
    /// Unused when the run starts; Cloudflare's tunnel is
    /// `temps-<name>-<install>`.
    pub name: String,
    /// Where it runs: a worker, or the control plane (id 0, ADR-107 D5).
    pub worker: NamedId,
}

/// `name` with its first letter upper-cased, to open a sentence.
fn sentence_start(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// What the certificate step finds for an address.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CertificateState {
    /// An unexpired, active certificate the listener can serve covers it.
    Covered,
    /// The address has a certificate record of its own that covers nothing:
    /// expired, or never issued. The run renews it in place and does not
    /// take it over, so undoing the run leaves it.
    Recorded,
    /// Nothing covers it and it has no record: the run creates one.
    #[default]
    Missing,
}

/// What a run is asked to do, resolved from the plan when it starts and
/// stored with the run so a resume does the same.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunInput {
    pub run_id: i32,
    pub project_id: i32,
    pub environment_id: i32,
    pub environment_name: String,
    pub option: PlanOptionKind,
    pub address: String,
    pub steps: Vec<PlanStep>,
    /// An existing tunnel to publish through.
    pub tunnel: Option<NamedId>,
    pub new_tunnel: Option<NewTunnel>,
    /// The user confirmed changing the hostname's tunnel choice.
    #[serde(default)]
    pub route_confirmed: bool,
    /// The hostname's tunnel choice as the plan saw it, which apply checked
    /// was still current: the choice `route_confirmed` agreed to change. A
    /// different one found when routing was made after apply and is kept.
    /// `None` for a run stored before this was recorded.
    #[serde(default)]
    pub planned_choice: Option<PreviousChoice>,
    /// The custom domain `address` was already attached as when the run
    /// started: undo keeps what another one attached since answers through.
    /// `None` when it was not attached, or for a run stored before this was
    /// recorded.
    #[serde(default)]
    pub existing_address_id: Option<i32>,
    /// In memory for the run only; never stored.
    #[serde(skip)]
    pub token: Option<String>,
    /// A direct ingress and the address DNS points at.
    pub direct: Option<(String, IpAddr)>,
    /// `direct` is a worker's listener, which is only ever sent the
    /// certificate named exactly like an address it serves, never a
    /// wildcard. `Some(false)` for the control plane's. `None` for a run
    /// stored before this was recorded: [`RunInput::direct_listener`] then
    /// reads it from what that run stored.
    #[serde(default)]
    pub direct_on_worker: Option<bool>,
    /// For Let's Encrypt; the signed-in user's.
    pub acme_email: Option<String>,
    /// The `direct` record's type at `address` as the plan saw it: what
    /// the run compares with before it writes (ADR 064 D4).
    #[serde(default)]
    pub dns_before: PlannedRecord,
    /// `dns-01` for a private address no CA can reach; `http-01` otherwise.
    #[serde(default)]
    pub certificate_challenge: Option<String>,
    /// For the direct way in through a managed zone: whether its record is
    /// proxied, the zone's default resolved when the run was planned (ADR
    /// 031). `None` (a run stored before this existed) leaves it to the
    /// zone's default at write time.
    #[serde(default)]
    pub dns_proxied: Option<bool>,
    /// For a private address: who it is for once the run is done, and who
    /// it was for before.
    #[serde(default)]
    pub audience: Option<(AddressAudience, AddressAudience)>,
    /// For a Cloudflare Access address (ADR 065 D9): the app in front of it.
    #[serde(default)]
    pub access: Option<AccessRun>,
    /// For a tailnet name: the worker that serves it (ADR 065 D4).
    #[serde(default)]
    pub serve: Option<ServeTarget>,
    /// For a Tailscale Service: what the run defines (ADR 065 D4).
    #[serde(default)]
    pub tailscale_service: Option<ServicePlan>,
    /// What the address answers besides HTTPS, as chosen in the plan
    /// (ADR 070 D1); `None` when the option offered no choice.
    #[serde(default)]
    pub http_policy: Option<HttpPolicy>,
    /// What the address kept when the run started: a choice made since is
    /// newer than this run's, and stays. `None` for a run stored before this
    /// was recorded.
    #[serde(default)]
    pub planned_http_policy: Option<KeptPolicy>,
    /// A pasted Tailscale OAuth client, in memory for the run only; never
    /// stored.
    #[serde(skip)]
    pub tailscale_credential: Option<TailscaleCredential>,
}

impl RunInput {
    /// The listener that ends TLS for the address: a worker's direct or
    /// private listener, or the control plane's.
    ///
    /// A run stored before `direct_on_worker` was recorded is read from what
    /// it did store: a direct way in names the control plane's ingress
    /// `control-plane` and a worker's by the worker, and a private one keeps
    /// the node it is for in its audience.
    pub fn direct_listener(&self) -> Listener {
        let on_worker = self.direct_on_worker.unwrap_or_else(|| match self.option {
            PlanOptionKind::PrivateWorker => self
                .audience
                .as_ref()
                .and_then(|(after, _)| after.private_node_id)
                .is_some_and(|node| node != temps_core::CONTROL_PLANE_NODE_ID),
            PlanOptionKind::DirectManagedDns | PlanOptionKind::DirectManualDns => self
                .direct
                .as_ref()
                .is_some_and(|(name, _)| name != super::service::CONTROL_PLANE),
            _ => false,
        });
        if on_worker {
            Listener::Worker
        } else {
            Listener::ControlPlane
        }
    }
}

/// The HTTPS-only choice an address keeps, none included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptPolicy {
    pub policy: Option<HttpPolicy>,
}

/// A Tailscale OAuth client, decrypted for the length of a call.
#[derive(Clone, PartialEq, Eq)]
pub struct TailscaleCredential {
    pub client_id: String,
    pub client_secret: String,
    /// The tailnet's API name, or `-` for the client's own.
    pub tailnet: String,
}

impl std::fmt::Debug for TailscaleCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TailscaleCredential")
            .field("client_id", &self.client_id)
            .field("client_secret", &"***")
            .field("tailnet", &self.tailnet)
            .finish()
    }
}

/// The Cloudflare Access application a run puts in front of its address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccessRun {
    pub provider_id: i32,
    /// An app that already covers the address: used as found, never
    /// journaled, so undo never touches it.
    pub existing: Option<AccessApp>,
    /// Otherwise the app the run creates: `temps-<host>-<install>`.
    pub name: String,
    pub policy: AccessPolicyAnswer,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRecord {
    pub state: RunState,
    pub steps: Vec<RunStep>,
    pub journal: Vec<JournalEntry>,
    pub undo: Vec<UndoResult>,
    pub error: Option<String>,
    pub live_url: Option<String>,
}

impl RunRecord {
    pub fn new(steps: &[PlanStep]) -> Self {
        Self {
            state: RunState::Running,
            steps: steps
                .iter()
                .map(|s| RunStep {
                    kind: s.kind,
                    label: s.label.clone(),
                    status: RunStepStatus::Pending,
                    detail: None,
                })
                .collect(),
            journal: Vec::new(),
            undo: Vec::new(),
            error: None,
            live_url: None,
        }
    }

    /// What the run created, oldest first.
    pub fn created(&self) -> Vec<RunResource> {
        created(&self.journal)
    }

    /// Whether a journal entry is still `pending`: a call whose outcome is
    /// not known. Undo and resume wait for the reconciler to resolve it.
    pub fn has_pending(&self) -> bool {
        self.journal
            .iter()
            .any(|e| e.state == JournalState::Pending)
    }

    /// Entries waiting for a user's decision.
    pub fn conflicts(&self) -> Vec<&JournalEntry> {
        self.journal
            .iter()
            .filter(|e| e.state == JournalState::Conflict)
            .collect()
    }
}

/// What became of what a failed run had made: removed, not removed
/// (`failed`, by label), or left in place on purpose, with why.
fn rolled_back(results: &[UndoResult], failed: &[String]) -> String {
    let kept: Vec<String> = results
        .iter()
        .filter_map(|result| {
            let why = result.kept.as_deref()?.trim_end_matches('.');
            Some(if result.label.contains(why) {
                result.label.trim_end_matches('.').to_string()
            } else {
                format!("{}: {why}", result.label)
            })
        })
        .collect();
    let removed = if !failed.is_empty() {
        format!(
            "Could not remove everything this run created: {}.",
            failed.join("; ")
        )
    } else if kept.is_empty() {
        "What this run had created was removed.".to_string()
    } else if kept.len() == results.len() {
        "Nothing this run had created was removed.".to_string()
    } else {
        "The rest of what this run had created was removed.".to_string()
    };
    if kept.is_empty() {
        removed
    } else {
        format!("{}. {removed}", kept.join("; "))
    }
}

/// The `done` entries' resources, oldest first.
pub fn created(journal: &[JournalEntry]) -> Vec<RunResource> {
    journal
        .iter()
        .filter(|e| e.state == JournalState::Done)
        .filter_map(|e| e.resource.clone())
        .collect()
}

/// What looking an intent up found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    Made(Box<RunResource>),
    Missing,
    /// It holds something neither the run nor what it replaced had.
    Changed(String),
}

fn describe_record(current: Option<&DnsRecordState>) -> String {
    match current {
        Some(record) if record.managed => format!("{} (set by Temps)", record.describe()),
        Some(record) => format!("{} (not set by Temps)", record.describe()),
        None => "no record".to_string(),
    }
}

/// The record holds what this run wrote: `content`, with its marker.
/// Whether a record's proxy flag differs from the one a write would set.
/// Unknown on either side (a provider without a proxy, or a write that
/// takes the zone's default) is no difference.
fn proxy_differs(current: Option<bool>, wanted: Option<bool>) -> bool {
    matches!((current, wanted), (Some(current), Some(wanted)) if current != wanted)
}

fn holds_this_run(record: &DnsRecordState, content: &str, run_id: i32) -> bool {
    record.managed && record.content == content && record.run_id == Some(run_id)
}

async fn look(ops: &dyn RunOps, run_id: i32, intent: &Intent) -> Result<Found, String> {
    if let Some(provider) = ops.providers().into_iter().find(|p| p.owns(intent)) {
        return provider.look(run_id, intent).await;
    }
    match intent {
        Intent::DnsRecord {
            hostname,
            record_type,
            ..
        } => Ok(match ops.read_dns_record(hostname, record_type).await? {
            None => Found::Missing,
            Some(record) if record.managed && record.run_id == Some(run_id) => {
                Found::Made(Box::new(RunResource::DnsRecord {
                    hostname: hostname.clone(),
                    label: record.label,
                    record_type: record_type.clone(),
                    content: Some(record.content),
                }))
            }
            Some(other) => Found::Changed(describe_record(Some(&other))),
        }),
        Intent::DnsChange {
            hostname,
            label,
            record_type,
            before,
            after,
        } => Ok(match ops.read_dns_record(hostname, record_type).await? {
            Some(record) if holds_this_run(&record, after, run_id) => {
                Found::Made(Box::new(RunResource::DnsChange {
                    hostname: hostname.clone(),
                    label: label.clone(),
                    record_type: record_type.clone(),
                    before: before.clone(),
                    after: after.clone(),
                }))
            }
            // Still what it was before the write: the write did not happen.
            Some(record) if record.unchanged_from(before) => Found::Missing,
            other => Found::Changed(describe_record(other.as_ref())),
        }),
        // The address's own column (ADR 070 D1): set when it holds the
        // choice, not set while it still holds what it held before.
        Intent::HttpPolicy {
            hostname,
            before,
            after,
        } => Ok(match ops.http_policy(hostname).await? {
            Some(current) if current == Some(*after) => {
                Found::Made(Box::new(RunResource::HttpPolicy {
                    hostname: hostname.clone(),
                    before: *before,
                    after: *after,
                }))
            }
            Some(current) if current == *before => Found::Missing,
            None => Found::Missing,
            Some(current) => Found::Changed(policy_text(current)),
        }),
        // Nothing in a `domains` row says which request created it, so a
        // row found under the name proves nothing: another operator's
        // request can create it between this run recording its intent and
        // its own create being refused as a duplicate. Adopting that row
        // would have undo delete someone else's record. A run whose create
        // failed, or was interrupted before it could record the row's id,
        // made nothing it can show; a row it did make is kept, and a resume
        // renews it in place like any record the address already had.
        Intent::Certificate { .. } => Ok(Found::Missing),
        // Same for an address: nothing on a custom domain row says which
        // request created it, so a row under the name (another operator's,
        // created between the run's check and its own create, which then
        // failed as a duplicate) is never adopted. Only the id a successful
        // create returned is the run's; an address the run may have made
        // without recording it is left in place, never removed by undo.
        Intent::CustomDomain { .. } => Ok(Found::Missing),
        other => Ok(match ops.find(run_id, other).await? {
            Some(resource) => Found::Made(Box::new(resource)),
            None => Found::Missing,
        }),
    }
}

/// A recorded HTTPS-only choice, in words.
fn policy_text(policy: Option<HttpPolicy>) -> String {
    match policy {
        Some(policy) => policy.describe().to_string(),
        None => "no recorded choice".to_string(),
    }
}

/// Where removing a `deleting` entry's resource stands, when its provider
/// finishes removing it elsewhere.
async fn removal(ops: &dyn RunOps, entry: &JournalEntry) -> Option<Result<Found, String>> {
    if !entry.deleting {
        return None;
    }
    let resource = entry.resource.as_ref()?;
    let provider = ops
        .providers()
        .into_iter()
        .find(|p| p.owns_resource(resource))?;
    provider.removal(resource).await
}

/// What resolving a pending entry decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Done,
    Absent,
    /// Temps cannot tell yet.
    Pending,
    Conflict,
}

fn chrono_of(duration: Duration) -> chrono::Duration {
    chrono::Duration::from_std(duration).unwrap_or(chrono::Duration::MAX)
}

/// Look a pending entry up at `now` and record what it found. A miss
/// proves absence only where the lookup is authoritative: at once for
/// Temps' own rows; for a provider's records only once the create call's
/// timeout and a settle delay have passed and a second miss a settle delay
/// after the first confirms it. A lookup that cannot answer backs off.
pub async fn resolve_pending(
    entry: &mut JournalEntry,
    ops: &dyn RunOps,
    run_id: i32,
    now: temps_core::DBDateTime,
) -> Resolution {
    if entry.state != JournalState::Pending {
        return match entry.state {
            JournalState::Done => Resolution::Done,
            // Settled by undo, which left it on purpose: nothing to do.
            JournalState::Absent | JournalState::Kept => Resolution::Absent,
            _ => Resolution::Conflict,
        };
    }
    if entry.next_lookup_at.is_some_and(|at| at > now) {
        return Resolution::Pending;
    }
    // Undo is removing it and the removal finishes elsewhere: done once it
    // is gone.
    if let Some(removal) = removal(ops, entry).await {
        return match removal {
            Ok(Found::Missing) => {
                entry.state = JournalState::Absent;
                entry.conflict = None;
                entry.failed_lookups = 0;
                entry.at = now;
                Resolution::Absent
            }
            Ok(Found::Changed(current)) => {
                entry.state = JournalState::Conflict;
                entry.conflict = Some(current);
                entry.at = now;
                Resolution::Conflict
            }
            Ok(Found::Made(_)) => {
                entry.conflict = None;
                Resolution::Pending
            }
            Err(error) => {
                entry.failed_lookups = entry.failed_lookups.saturating_add(1);
                entry.next_lookup_at = Some(now + chrono_of(lookup_backoff(entry.failed_lookups)));
                entry.conflict = Some(format!("The last check could not answer: {error}"));
                Resolution::Pending
            }
        };
    }
    let found = match look(ops, run_id, &entry.intent).await {
        Ok(found) => found,
        Err(error) => {
            entry.failed_lookups = entry.failed_lookups.saturating_add(1);
            entry.next_lookup_at = Some(now + chrono_of(lookup_backoff(entry.failed_lookups)));
            entry.conflict = Some(format!("The last check could not answer: {error}"));
            return Resolution::Pending;
        }
    };
    entry.failed_lookups = 0;
    entry.next_lookup_at = None;
    entry.conflict = None;
    match found {
        Found::Made(resource) => {
            entry.state = JournalState::Done;
            entry.resource = Some(*resource);
            entry.first_miss_at = None;
            entry.at = now;
            Resolution::Done
        }
        Found::Changed(current) => {
            entry.state = JournalState::Conflict;
            entry.conflict = Some(current);
            entry.at = now;
            Resolution::Conflict
        }
        Found::Missing => match entry.intent.authority() {
            LookupAuthority::Immediate => {
                entry.state = JournalState::Absent;
                entry.at = now;
                Resolution::Absent
            }
            LookupAuthority::Settled { timeout, settle } => {
                let since = entry.pending_since.unwrap_or(entry.at);
                if now < since + chrono_of(timeout + settle) {
                    // Too soon for a miss to mean anything.
                    return Resolution::Pending;
                }
                match entry.first_miss_at {
                    None => {
                        entry.first_miss_at = Some(now);
                        Resolution::Pending
                    }
                    Some(first) if now >= first + chrono_of(settle) => {
                        entry.state = JournalState::Absent;
                        entry.at = now;
                        Resolution::Absent
                    }
                    Some(_) => Resolution::Pending,
                }
            }
        },
    }
}

/// What a reconcile pass left.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reconciled {
    pub resolved: usize,
    /// Entries Temps still cannot tell about.
    pub pending: usize,
    pub conflicts: usize,
    /// Pending for more than [`CHECK_BY_HAND_AFTER`]: what to check.
    pub check_by_hand: Vec<String>,
    /// Why the last lookups could not answer.
    pub errors: Vec<String>,
}

/// Resolve every `pending` entry ([`resolve_pending`]). An entry Temps
/// cannot tell about stays pending: it does not guess.
pub async fn reconcile_journal(
    journal: &mut [JournalEntry],
    ops: &dyn RunOps,
    run_id: i32,
    now: temps_core::DBDateTime,
) -> Reconciled {
    let mut out = Reconciled::default();
    for entry in journal.iter_mut() {
        if entry.state != JournalState::Pending {
            out.conflicts += usize::from(entry.state == JournalState::Conflict);
            continue;
        }
        match resolve_pending(entry, ops, run_id, now).await {
            Resolution::Done | Resolution::Absent => out.resolved += 1,
            Resolution::Conflict => {
                out.resolved += 1;
                out.conflicts += 1;
            }
            Resolution::Pending => {
                out.pending += 1;
                if let Some(error) = entry.conflict.clone() {
                    out.errors.push(error);
                }
                let since = entry.pending_since.unwrap_or(entry.at);
                if now - since >= chrono_of(CHECK_BY_HAND_AFTER) {
                    out.check_by_hand.push(entry.intent.check_by_hand());
                }
            }
        }
    }
    out
}

/// Answer a conflict (ADR 064 D4). While undoing, `keep` leaves the record
/// as someone else set it and `overwrite` restores what was there before;
/// otherwise `keep` skips the step and `overwrite` takes the value there
/// now as the one to change. The decision is journaled with the entry.
pub fn decide(
    journal: &mut [JournalEntry],
    key: &str,
    decision: Decision,
    undoing: bool,
    providers: &[Box<dyn ProviderRun + '_>],
) -> Result<(), String> {
    let entry = journal
        .iter_mut()
        .find(|e| e.key == key)
        .ok_or_else(|| format!("This run has no step `{key}`."))?;
    if entry.state != JournalState::Conflict {
        return Err(format!(
            "{} is not waiting for a decision.",
            entry.intent.describe()
        ));
    }
    if undoing
        && decision == Decision::Overwrite
        && matches!(entry.intent, Intent::DnsRecord { .. })
    {
        // Removing a record needs this run's marker on it (ADR 064 D4).
        return Err(format!(
            "Temps never deletes a DNS record it did not write, and {} now holds {}, which this \
             run did not set. Keep it, or remove it yourself at your DNS provider.",
            entry.intent.describe(),
            entry.conflict.as_deref().unwrap_or("something else")
        ));
    }
    // A provider's own entries are decided by its rules (ADR-117 D3).
    if let Some(decided) = providers
        .iter()
        .find(|p| p.owns(&entry.intent))
        .and_then(|p| p.decide(entry, decision, undoing))
    {
        return decided;
    }
    entry.at = chrono::Utc::now();
    if undoing {
        entry.undo_decision = Some(decision);
        // A change whose outcome was in conflict before undo started has
        // its before state in the intent: that is what restoring writes.
        if decision == Decision::Overwrite && entry.resource.is_none() && !entry.unwritten {
            if let Intent::DnsChange {
                hostname,
                label,
                record_type,
                before,
                after,
            } = &entry.intent
            {
                entry.resource = Some(RunResource::DnsChange {
                    hostname: hostname.clone(),
                    label: label.clone(),
                    record_type: record_type.clone(),
                    before: before.clone(),
                    after: after.clone(),
                });
            }
        }
        // Restoring needs what it would restore; a record the run never
        // wrote has nothing to put back, and is left as it is.
        entry.state = match (decision, &entry.resource) {
            (Decision::Overwrite, Some(_)) => JournalState::Done,
            _ => JournalState::Absent,
        };
    } else {
        entry.decision = Some(decision);
        entry.state = JournalState::Absent;
    }
    Ok(())
}

pub enum Outcome {
    Done(Option<String>),
    Skipped(String),
    Failed(String),
    /// Nothing is wrong, but it is not there yet.
    Stalled(String),
    /// Someone else changed what the step changes: nothing is touched
    /// until a user decides.
    Conflict(String),
}

/// Whether a journaled step has to make its call.
pub enum Begin {
    /// An earlier attempt created it already.
    Have(Box<RunResource>),
    /// The pending entry is stored; make the call.
    Go,
}

/// Why a journaled step cannot make its call.
pub enum Hold {
    Failed(String),
    /// An earlier attempt may have made it; Temps cannot tell yet.
    Wait(String),
    Conflict(String),
}

impl From<Hold> for Outcome {
    fn from(hold: Hold) -> Self {
        match hold {
            Hold::Failed(error) => Outcome::Failed(error),
            Hold::Wait(reason) => Outcome::Stalled(reason),
            Hold::Conflict(reason) => Outcome::Conflict(reason),
        }
    }
}

struct Context {
    provider_id: Option<i32>,
    connector_id: Option<i32>,
    /// The Access application in front of the address, once known.
    access: Option<AccessBinding>,
}

struct Runner<'a> {
    input: &'a RunInput,
    ops: &'a dyn RunOps,
    sink: &'a dyn RunSink,
    timing: Timing,
    record: RunRecord,
    ctx: Context,
}

/// Why a step waits for an earlier attempt's outcome.
pub fn wait_message(entry: &JournalEntry, now: temps_core::DBDateTime) -> String {
    format!(
        "An earlier attempt may have made {} already, and Temps cannot tell yet{}. It never \
         makes it twice: it checks again every minute; resume once it has.{}",
        entry.intent.describe(),
        entry
            .conflict
            .as_deref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default(),
        if now - entry.pending_since.unwrap_or(entry.at) >= chrono_of(CHECK_BY_HAND_AFTER) {
            format!(" {}", entry.intent.check_by_hand())
        } else {
            String::new()
        }
    )
}

fn conflict_message(entry: &JournalEntry) -> String {
    format!(
        "{} was changed by someone else while this run was working on it: it is now {}. \
         Temps leaves it alone until you decide: keep that value, or let Temps set it.",
        entry.intent.describe(),
        entry.conflict.as_deref().unwrap_or("something else")
    )
}

fn record_type(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(_) => "A",
        IpAddr::V6(_) => "AAAA",
    }
}

impl Runner<'_> {
    /// Progress that is not a journal entry: a failed save is logged, and
    /// the next one carries it.
    async fn save(&self) {
        if let Err(error) = self.sink.save(&self.record).await {
            tracing::warn!(
                run = self.input.run_id,
                "could not save reachability run progress: {error}"
            );
        }
    }

    async fn set(&mut self, index: usize, status: RunStepStatus, detail: Option<String>) {
        if let Some(step) = self.record.steps.get_mut(index) {
            step.status = status;
            step.detail = detail;
        }
        self.save().await;
    }

    fn known(&self, intent: &Intent) -> bool {
        let key = intent.key(self.input.run_id);
        self.record
            .journal
            .iter()
            .any(|e| e.key == key && !matches!(e.state, JournalState::Absent | JournalState::Kept))
    }

    /// Before a creating call: reuse what an earlier attempt made, else
    /// store a pending entry. Nothing is called when that cannot be stored,
    /// nor while an earlier attempt's outcome is unknown.
    async fn begin(&mut self, intent: &Intent) -> Result<Begin, Hold> {
        let key = intent.key(self.input.run_id);
        let now = chrono::Utc::now();
        match self.record.journal.iter().position(|e| e.key == key) {
            Some(at) => {
                let run_id = self.input.run_id;
                let entry = &mut self.record.journal[at];
                if entry.deleting {
                    return Err(Hold::Failed(format!(
                        "Undo has started removing {}, and a tunnel being removed is never \
                         reused. Undo this run again to finish, then make it reachable again.",
                        intent.describe()
                    )));
                }
                match (entry.state, entry.resource.clone()) {
                    (JournalState::Done, Some(resource)) => {
                        return Ok(Begin::Have(Box::new(resource)))
                    }
                    (JournalState::Pending, _) => {
                        let resolution = resolve_pending(entry, self.ops, run_id, now).await;
                        let entry = entry.clone();
                        self.save().await;
                        match resolution {
                            Resolution::Done => {
                                if let Some(resource) = entry.resource {
                                    return Ok(Begin::Have(Box::new(resource)));
                                }
                            }
                            Resolution::Absent => {}
                            Resolution::Pending => {
                                return Err(Hold::Wait(wait_message(&entry, now)))
                            }
                            Resolution::Conflict => {
                                return Err(Hold::Conflict(conflict_message(&entry)))
                            }
                        }
                    }
                    (JournalState::Conflict, _) => {
                        return Err(Hold::Conflict(conflict_message(entry)))
                    }
                    _ => {}
                }
                let entry = &mut self.record.journal[at];
                entry.intent = intent.clone();
                entry.state = JournalState::Pending;
                entry.resource = None;
                entry.at = now;
                entry.pending_since = Some(now);
                entry.first_miss_at = None;
                entry.failed_lookups = 0;
                entry.next_lookup_at = None;
                entry.conflict = None;
                entry.unwritten = false;
            }
            None => {
                self.record
                    .journal
                    .push(JournalEntry::pending(key.clone(), intent.clone(), now))
            }
        }
        self.sink.save(&self.record).await.map_err(|error| {
            Hold::Failed(format!(
                "Temps could not record that it is about to create {}, so it did not: {error}",
                intent.describe()
            ))
        })?;
        Ok(Begin::Go)
    }

    /// After the call: `Some` what it made, `None` nothing.
    async fn finish(&mut self, key: &str, resource: Option<RunResource>) {
        if let Some(entry) = self.record.journal.iter_mut().find(|e| e.key == key) {
            entry.state = if resource.is_some() {
                JournalState::Done
            } else {
                JournalState::Absent
            };
            entry.resource = resource;
            entry.at = chrono::Utc::now();
        }
        self.save().await;
    }

    /// After a failed call: it may have made something anyway, so look,
    /// unless the provider refused it outright. What cannot be told yet
    /// stays pending; undo stops there and the reconciler resolves it.
    async fn finish_failed(&mut self, intent: &Intent, maybe_applied: bool) {
        let key = intent.key(self.input.run_id);
        if !maybe_applied {
            return self.finish(&key, None).await;
        }
        let run_id = self.input.run_id;
        if let Some(entry) = self.record.journal.iter_mut().find(|e| e.key == key) {
            let resolution = resolve_pending(entry, self.ops, run_id, chrono::Utc::now()).await;
            if resolution == Resolution::Pending {
                tracing::warn!(
                    run = run_id,
                    "could not tell yet whether {} was created",
                    intent.describe()
                );
            }
        }
        self.save().await;
    }

    /// Resolve the pending entry under `key`, if there is one.
    async fn settle(&mut self, key: &str) -> Resolution {
        let run_id = self.input.run_id;
        let Some(entry) = self.record.journal.iter_mut().find(|e| e.key == key) else {
            return Resolution::Absent;
        };
        let resolution = resolve_pending(entry, self.ops, run_id, chrono::Utc::now()).await;
        self.save().await;
        resolution
    }

    /// Records on the address what it answers besides HTTPS (ADR 070 D1),
    /// so making it reachable again offers the same choice. Nothing is
    /// journaled when the address already keeps it.
    async fn record_http_policy(&mut self, address: &str) -> Outcome {
        let Some(after) = self.input.http_policy else {
            return Outcome::Skipped("No choice to record.".into());
        };
        let done = format!(
            "{address} keeps {}; making it reachable again offers the same.",
            after.describe()
        );
        let key = Intent::HttpPolicy {
            hostname: address.to_string(),
            before: None,
            after,
        }
        .key(self.input.run_id);
        // An earlier attempt read what it held before; that stays the
        // value undo puts back.
        let journaled = self
            .record
            .journal
            .iter()
            .find(|e| e.key == key && e.state != JournalState::Absent)
            .and_then(|e| match &e.intent {
                Intent::HttpPolicy { before, .. } => Some(*before),
                _ => None,
            });
        let before = match journaled {
            Some(before) => before,
            None => match self.ops.http_policy(address).await {
                Ok(Some(current)) if current == Some(after) => {
                    return Outcome::Skipped(format!(
                        "{address} already keeps {}.",
                        after.describe()
                    ))
                }
                // Chosen since this run started, by a later setup or in the
                // domain's settings: a resumed run never takes that back.
                Ok(Some(current))
                    if self
                        .input
                        .planned_http_policy
                        .is_some_and(|planned| planned.policy != current) =>
                {
                    return Outcome::Skipped(format!(
                        "What {address} answers was chosen again after this run started ({}), \
                         so that choice stays.",
                        policy_text(current)
                    ))
                }
                Ok(Some(current)) => current,
                Ok(None) => {
                    return Outcome::Failed(format!(
                        "{address} is not attached to this environment any more, so its choice \
                         ({}) was not recorded. Make it reachable again.",
                        after.describe()
                    ))
                }
                Err(error) => {
                    return Outcome::Failed(format!(
                        "Temps could not read what {address} answers, so it did not record \
                         the choice ({}): {error} Retry the run.",
                        after.describe()
                    ))
                }
            },
        };
        let intent = Intent::HttpPolicy {
            hostname: address.to_string(),
            before,
            after,
        };
        match self.begin(&intent).await {
            Err(hold) => hold.into(),
            Ok(Begin::Have(_)) => Outcome::Done(Some(done)),
            Ok(Begin::Go) => match self
                .ops
                .set_http_policy(address, Some(after), Some(before))
                .await
            {
                Ok(()) => {
                    self.finish(
                        &intent.key(self.input.run_id),
                        Some(RunResource::HttpPolicy {
                            hostname: address.to_string(),
                            before,
                            after,
                        }),
                    )
                    .await;
                    Outcome::Done(Some(done))
                }
                Err(error) => {
                    self.finish_failed(&intent, true).await;
                    Outcome::Failed(format!(
                        "Temps could not record what {address} answers ({}): {error} Retry the \
                         run.",
                        after.describe()
                    ))
                }
            },
        }
    }

    /// Add `purpose`'s Cloudflare rule for `host` (ADR 070 D1). A token
    /// without the permission, or any refusal, publishes anyway: the step
    /// is skipped and says what is missing and what stays exposed (D3).
    /// Point `host` at `ip` (ADR 064 D4): read the record just before
    /// writing, write nothing when it is not what the plan saw, journal a
    /// change with the value it replaces.
    async fn set_dns_record(&mut self, host: &str, ip: IpAddr) -> Outcome {
        if let Some(why) = temps_core::known_proxies::origin_refusal(ip) {
            return Outcome::Failed(format!("Temps wrote no record for {host}: {why}"));
        }
        let run_id = self.input.run_id;
        let kind = record_type(ip).to_string();
        let content = ip.to_string();
        let key = Intent::DnsRecord {
            hostname: host.to_string(),
            label: String::new(),
            record_type: kind.clone(),
        }
        .key(run_id);
        let done = Outcome::Done(Some(format!("{host} points at {ip}.")));
        let mut decision = None;
        if let Some(entry) = self.record.journal.iter().find(|e| e.key == key).cloned() {
            decision = entry.decision;
            match self.settle(&key).await {
                Resolution::Done => return done,
                Resolution::Absent => {}
                Resolution::Pending => {
                    let entry = self
                        .record
                        .journal
                        .iter()
                        .find(|e| e.key == key)
                        .cloned()
                        .unwrap_or(entry);
                    return Outcome::Stalled(wait_message(&entry, chrono::Utc::now()));
                }
                Resolution::Conflict => {
                    let entry = self
                        .record
                        .journal
                        .iter()
                        .find(|e| e.key == key)
                        .cloned()
                        .unwrap_or(entry);
                    return Outcome::Conflict(conflict_message(&entry));
                }
            }
        }
        if decision == Some(Decision::Keep) {
            return Outcome::Skipped(format!(
                "Left the {kind} record for {host} as someone else set it, as you chose."
            ));
        }
        let current = match self.ops.read_dns_record(host, &kind).await {
            Ok(current) => current,
            Err(error) => {
                return Outcome::Failed(format!(
                    "Temps could not read the {kind} record for {host} just before writing it, \
                     so it wrote nothing: {error} Try again in a minute."
                ))
            }
        };
        let before = if decision == Some(Decision::Overwrite) {
            current.clone()
        } else {
            match (&self.input.dns_before, &current) {
                (PlannedRecord::Absent, None) => None,
                (PlannedRecord::Present { record }, Some(now)) if now.unchanged_from(record) => {
                    Some(now.clone())
                }
                (PlannedRecord::Unknown, _) => {
                    return Outcome::Failed(format!(
                        "When this plan was made Temps could not read the {kind} record for \
                         {host}, so it will not write over one you have not seen. Plan again."
                    ))
                }
                (planned, now) => {
                    let was = match planned {
                        PlannedRecord::Present { record } => describe_record(Some(record)),
                        _ => "no record".to_string(),
                    };
                    let intent = match now {
                        Some(now) => Intent::DnsChange {
                            hostname: host.to_string(),
                            label: now.label.clone(),
                            record_type: kind.clone(),
                            before: now.clone(),
                            after: content.clone(),
                        },
                        None => Intent::DnsRecord {
                            hostname: host.to_string(),
                            label: String::new(),
                            record_type: kind.clone(),
                        },
                    };
                    let mut entry = JournalEntry::pending(key.clone(), intent, chrono::Utc::now());
                    entry.state = JournalState::Conflict;
                    entry.pending_since = None;
                    entry.unwritten = true;
                    entry.conflict = Some(describe_record(now.as_ref()));
                    self.record.journal.retain(|e| e.key != key);
                    self.record.journal.push(entry);
                    self.save().await;
                    return Outcome::Conflict(format!(
                        "The {kind} record for {host} changed at your DNS provider after this \
                         plan was made: it is now {} (the plan saw {was}). Temps wrote \
                         nothing. Keep that value, or let Temps point {host} at {ip}.",
                        describe_record(now.as_ref())
                    ));
                }
            }
        };
        let proxied = self.record_proxied();
        // Already right only when the proxy flag is too: a DNS-only record at
        // the right address in a zone that proxies by default is changed
        // (and journaled, so undo puts the flag back).
        let proxy_only = match before.as_ref() {
            Some(b) if b.content == content => {
                if !proxy_differs(b.proxied, proxied) {
                    return Outcome::Skipped(format!("{host} already points at {ip}."));
                }
                true
            }
            _ => false,
        };
        let intent = match &before {
            None => Intent::DnsRecord {
                hostname: host.to_string(),
                label: String::new(),
                record_type: kind.clone(),
            },
            Some(before) => Intent::DnsChange {
                hostname: host.to_string(),
                label: before.label.clone(),
                record_type: kind.clone(),
                before: before.clone(),
                after: content.clone(),
            },
        };
        match self.begin(&intent).await {
            Err(hold) => hold.into(),
            Ok(Begin::Have(_)) => done,
            Ok(Begin::Go) => match self
                .ops
                .write_dns_record(host, &kind, &content, Some(run_id), proxied)
                .await
            {
                Ok(label) => {
                    let (resource, detail) = match intent.clone() {
                        Intent::DnsChange {
                            hostname,
                            record_type,
                            before,
                            after,
                            ..
                        } => {
                            let detail = if proxy_only {
                                format!(
                                    "{host} still points at {ip}, now {}.",
                                    if proxied == Some(true) {
                                        "proxied"
                                    } else {
                                        "DNS only"
                                    }
                                )
                            } else {
                                format!("{host} changed from {} to {ip}.", before.describe())
                            };
                            (
                                RunResource::DnsChange {
                                    hostname,
                                    label,
                                    record_type,
                                    before,
                                    after,
                                },
                                detail,
                            )
                        }
                        _ => (
                            RunResource::DnsRecord {
                                hostname: host.to_string(),
                                label,
                                record_type: kind.clone(),
                                content: Some(content.clone()),
                            },
                            format!("{host} points at {ip}."),
                        ),
                    };
                    self.finish(&key, Some(resource)).await;
                    Outcome::Done(Some(detail))
                }
                Err(error) => {
                    self.finish_failed(&intent, error.maybe_applied).await;
                    Outcome::Failed(error.message)
                }
            },
        }
    }

    /// The proxy flag the run's record is written with: the zone's own
    /// default for a direct way in through a zone Temps manages (ADR 031),
    /// whose certificate comes over DNS-01 and so works behind the proxy;
    /// DNS only otherwise (a private listener no proxy can reach).
    fn record_proxied(&self) -> Option<bool> {
        if self.input.option == PlanOptionKind::DirectManagedDns {
            self.input.dns_proxied
        } else {
            Some(false)
        }
    }

    /// The address's id, from what attached it: the journal, else its row.
    async fn address_id(&self) -> Result<String, String> {
        let address = &self.input.address;
        let attached = created(&self.record.journal)
            .into_iter()
            .find_map(|r| match r {
                RunResource::CustomDomain { id, domain } if domain == *address => Some(id),
                _ => None,
            });
        let id = match attached {
            Some(id) => id,
            None => match self.ops.find_custom_domain(address).await? {
                Some((id, environment_id)) if environment_id == self.input.environment_id => id,
                _ => {
                    return Err(format!(
                        "{address} is not attached to {} any more.",
                        self.input.environment_name
                    ))
                }
            },
        };
        Ok(temps_core::worker_ingress::private_address_id(true, id))
    }

    /// Record `resource` as done under `intent`'s key without a call: what
    /// this run found rather than made.
    async fn record_found(&mut self, intent: &Intent, resource: RunResource) {
        let key = intent.key(self.input.run_id);
        let now = chrono::Utc::now();
        let entry = match self.record.journal.iter().position(|e| e.key == key) {
            Some(at) => &mut self.record.journal[at],
            None => {
                self.record
                    .journal
                    .push(JournalEntry::pending(key, intent.clone(), now));
                let last = self.record.journal.len() - 1;
                &mut self.record.journal[last]
            }
        };
        entry.state = JournalState::Done;
        entry.resource = Some(resource);
        entry.pending_since = None;
        entry.at = now;
        self.save().await;
    }

    /// ADR 065 D9: an Access address names the app whose JWTs the listener
    /// accepts; without one it is never set.
    fn bound_to_access(
        &self,
        mut after: AddressAudience,
        address: &str,
    ) -> Result<AddressAudience, String> {
        if after.gate == Some(temps_core::gate::GateKind::CloudflareAccess) {
            match self.ctx.access.clone() {
                Some(binding) => after.gate_access = Some(binding),
                None => {
                    return Err(format!(
                        "No Cloudflare Access app is known for {address}, so Temps did not \
                         change who it is for."
                    ))
                }
            }
        }
        Ok(after)
    }

    /// The audience to attach `address` with: the restricted one this run
    /// sets (signed-in, private or tailnet), when it sets one, so the row
    /// is never public, not even if the run stops right after inserting it
    /// (a route table serves a new row at once, pending or not). A tailnet
    /// audience is attached with nobody on its list, so it admits nobody
    /// until setting the audience writes who it admits.
    fn restricted_on_attach(&self, address: &str) -> Result<Option<AddressAudience>, String> {
        let sets_audience = self
            .input
            .steps
            .iter()
            .any(|step| step.kind == StepKind::SetAudience);
        match self.input.audience.clone() {
            Some((after, _)) if sets_audience && after.audience != Audience::Public => {
                let mut initial = self.bound_to_access(after, address)?;
                initial.principals.clear();
                Ok(Some(initial))
            }
            _ => Ok(None),
        }
    }

    /// Who `address` is for until this run says otherwise: as it attached
    /// it, or as it was when the run started. Anything else was chosen
    /// since, and is not this run's to replace.
    fn audience_to_change(
        &self,
        before: &AddressAudience,
        address: &str,
    ) -> Result<AddressAudience, String> {
        let attached = self.record.journal.iter().any(|e| {
            e.state == JournalState::Done
                && matches!(&e.resource, Some(RunResource::CustomDomain { domain, .. })
                    if domain == address)
        });
        if attached {
            Ok(self.restricted_on_attach(address)?.unwrap_or_default())
        } else {
            Ok(before.clone())
        }
    }

    async fn step(&mut self, index: usize, kind: StepKind) -> Outcome {
        let ops = self.ops;
        if let Some(provider) = ops.providers().into_iter().find(|p| p.runs(kind)) {
            return provider.step(self, kind).await;
        }
        let input = self.input;
        let address = input.address.clone();
        match kind {
            StepKind::SaveDnsProvider => {
                let Some(new) = &input.new_tunnel else {
                    return Outcome::Skipped("No new tunnel.".into());
                };
                let intent = Intent::DnsProvider {
                    name: new.provider_name.clone(),
                };
                let resource = match self.begin(&intent).await {
                    Err(hold) => return hold.into(),
                    Ok(Begin::Have(resource)) => *resource,
                    Ok(Begin::Go) => {
                        let Some(token) = &input.token else {
                            self.finish(&intent.key(input.run_id), None).await;
                            return Outcome::Failed(
                                "Paste the Cloudflare API token again: Temps never stores it \
                                 until the run saves it."
                                    .into(),
                            );
                        };
                        match self
                            .ops
                            .save_dns_provider(input.run_id, &new.provider_name, &new.zone, token)
                            .await
                        {
                            Ok(id) => {
                                let resource = RunResource::DnsProvider {
                                    id,
                                    name: new.provider_name.clone(),
                                };
                                self.finish(&intent.key(input.run_id), Some(resource.clone()))
                                    .await;
                                resource
                            }
                            Err(error) => {
                                self.finish_failed(&intent, true).await;
                                return Outcome::Failed(error);
                            }
                        }
                    }
                };
                if let RunResource::DnsProvider { id, name } = resource {
                    self.ctx.provider_id = Some(id);
                    Outcome::Done(Some(format!("Added as {name}.")))
                } else {
                    Outcome::Failed("The saved Cloudflare account could not be found.".into())
                }
            }
            StepKind::ManageDomain => {
                let Some(new) = &input.new_tunnel else {
                    return Outcome::Skipped("No new tunnel.".into());
                };
                let Some(provider_id) = self.ctx.provider_id else {
                    return Outcome::Failed(
                        "No Cloudflare account to manage the domain with.".into(),
                    );
                };
                let zone = new.zone.clone();
                let add = Intent::ManagedDomain {
                    provider_id,
                    domain: zone.clone(),
                };
                let enable = Intent::AutoManageEnabled {
                    provider_id,
                    domain: zone.clone(),
                };
                let state = if self.known(&add) || self.known(&enable) {
                    None
                } else {
                    match self.ops.managed_zone(provider_id, &zone).await {
                        Ok(state) => state,
                        Err(error) => return Outcome::Failed(error),
                    }
                };
                let mut verified = state.is_some_and(|s| s.verified);
                let found = state.is_some();
                match state {
                    None if !self.known(&enable) => {
                        self.set(
                            index,
                            RunStepStatus::Running,
                            Some(format!("Adding {zone} to Temps…")),
                        )
                        .await;
                        match self.begin(&add).await {
                            Err(hold) => return hold.into(),
                            Ok(Begin::Have(_)) => {
                                verified = self
                                    .ops
                                    .managed_zone(provider_id, &zone)
                                    .await
                                    .ok()
                                    .flatten()
                                    .is_some_and(|s| s.verified);
                            }
                            Ok(Begin::Go) => {
                                if let Err(error) =
                                    self.ops.add_managed_zone(provider_id, &zone).await
                                {
                                    self.finish_failed(&add, true).await;
                                    return Outcome::Failed(error);
                                }
                                self.finish(
                                    &add.key(input.run_id),
                                    Some(RunResource::ManagedDomain {
                                        provider_id,
                                        domain: zone.clone(),
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    Some(ZoneState {
                        auto_manage: true, ..
                    }) => {}
                    _ => match self.begin(&enable).await {
                        Err(hold) => return hold.into(),
                        Ok(Begin::Have(_)) => {}
                        Ok(Begin::Go) => {
                            if let Err(error) =
                                self.ops.set_auto_manage(provider_id, &zone, true).await
                            {
                                self.finish_failed(&enable, true).await;
                                return Outcome::Failed(error);
                            }
                            self.finish(
                                &enable.key(input.run_id),
                                Some(RunResource::AutoManageEnabled {
                                    provider_id,
                                    domain: zone.clone(),
                                }),
                            )
                            .await;
                        }
                    },
                }
                if !verified {
                    self.set(
                        index,
                        RunStepStatus::Running,
                        Some("Checking the token can manage it…".into()),
                    )
                    .await;
                    match self.ops.verify_zone(provider_id, &zone).await {
                        Ok(true) => {}
                        Ok(false) => {
                            return Outcome::Failed(format!(
                                "Cloudflare did not confirm the token can manage {zone}. Add \
                                 the zone to the token's Zone Resources (or, if your domain's \
                                 zone in Cloudflare is not {zone}, use a hostname right under \
                                 it), then try again."
                            ))
                        }
                        Err(error) => return Outcome::Failed(error),
                    }
                }
                Outcome::Done(Some(if found {
                    "Already in Temps.".into()
                } else {
                    "Added and verified.".into()
                }))
            }
            StepKind::WaitForTunnel => {
                let (Some(id), Some(new)) = (self.ctx.connector_id, &input.new_tunnel) else {
                    return Outcome::Skipped("No new tunnel.".into());
                };
                // "The control plane is connected." reads as a sentence too.
                let worker = NamedId {
                    id: new.worker.id,
                    name: sentence_start(&new.worker.name),
                };
                let mut waited = Duration::ZERO;
                loop {
                    match self.ops.tunnel_status(id).await {
                        Ok(status) if status.status == "error" => {
                            return Outcome::Failed(
                                status
                                    .last_error
                                    .unwrap_or_else(|| "Cloudflare refused the tunnel.".into()),
                            )
                        }
                        Ok(status) => {
                            if let Some((_, state, links, error)) =
                                status.replicas.iter().find(|r| r.0 == worker.id)
                            {
                                match state.as_str() {
                                    "ready" => {
                                        return Outcome::Done(Some(match links {
                                            Some(n) => format!(
                                                "{} has {n} connection{} to Cloudflare.",
                                                worker.name,
                                                if *n == 1 { "" } else { "s" }
                                            ),
                                            None => format!("{} is connected.", worker.name),
                                        }))
                                    }
                                    "refused" => {
                                        return Outcome::Failed(format!(
                                            "{} could not run the tunnel{}",
                                            worker.name,
                                            error
                                                .as_ref()
                                                .map(|e| format!(": {e}"))
                                                .unwrap_or_else(|| ".".into())
                                        ))
                                    }
                                    _ => {
                                        self.set(
                                            index,
                                            RunStepStatus::Running,
                                            Some(match error {
                                                Some(e) => format!("{state}: {e}"),
                                                None => format!("{}: {state}", worker.name),
                                            }),
                                        )
                                        .await
                                    }
                                }
                            }
                        }
                        // A missed poll is not a failure; the deadline still applies.
                        Err(error) => {
                            self.set(
                                index,
                                RunStepStatus::Running,
                                Some(format!("Status unavailable: {error}")),
                            )
                            .await
                        }
                    }
                    if waited >= self.timing.connect {
                        // Slow is not broken: the rest can be set up meanwhile.
                        return Outcome::Done(Some(format!(
                            "{} has not connected yet; it keeps trying.",
                            worker.name
                        )));
                    }
                    self.ops.sleep(self.timing.poll).await;
                    waited += self.timing.poll.max(Duration::from_millis(1));
                }
            }
            StepKind::AttachDomain => {
                let intent = Intent::CustomDomain {
                    domain: address.clone(),
                    environment_id: input.environment_id,
                };
                // An earlier attempt of this run began attaching it and
                // cannot show what it made (interrupted before it recorded
                // the row's id). A row there now may be that one, or
                // another operator's: nothing says which, so it is never
                // adopted, and never taken as the address as it was before
                // this run (undo would put that back, opening a private
                // address to everyone).
                let began_before =
                    self.record.journal.iter().any(|e| {
                        e.key == intent.key(input.run_id) && e.state == JournalState::Absent
                    });
                if !self.known(&intent) {
                    match self.ops.find_custom_domain(&address).await {
                        Ok(Some((_, environment_id)))
                            if environment_id == input.environment_id && began_before =>
                        {
                            return Outcome::Failed(format!(
                                "{address} is attached to {} now, but this run was interrupted \
                                 while attaching it, so Temps cannot tell whether it is the \
                                 address this run made. It left it as it is and changed nothing \
                                 on it. Check who {address} is for in its domain settings, then \
                                 set it up again.",
                                input.environment_name
                            ));
                        }
                        Ok(Some((_, environment_id))) if environment_id == input.environment_id => {
                            return Outcome::Skipped(format!(
                                "Already on {}.",
                                input.environment_name
                            ))
                        }
                        Ok(Some(_)) => {
                            return Outcome::Failed(format!(
                                "{address} is attached to another environment. Remove it there \
                                 first, or use another hostname."
                            ))
                        }
                        Ok(None) => {}
                        Err(error) => return Outcome::Failed(error),
                    }
                }
                // ADR 065: an address this run restricts (signed-in,
                // private, tailnet) is attached already restricted, so no
                // route table ever serves it open between this step and
                // SetAudience, nor after a crash between the insert and the
                // journal recording it.
                let initial = match self.restricted_on_attach(&address) {
                    Ok(initial) => initial,
                    Err(error) => return Outcome::Failed(error),
                };
                match self.begin(&intent).await {
                    Err(hold) => hold.into(),
                    Ok(Begin::Have(_)) => Outcome::Done(None),
                    Ok(Begin::Go) => match self
                        .ops
                        .attach_domain(
                            input.project_id,
                            input.environment_id,
                            &address,
                            initial.as_ref(),
                        )
                        .await
                    {
                        Ok(id) => {
                            self.finish(
                                &intent.key(input.run_id),
                                Some(RunResource::CustomDomain {
                                    id,
                                    domain: address.clone(),
                                }),
                            )
                            .await;
                            Outcome::Done(None)
                        }
                        Err(error) => {
                            self.finish_failed(&intent, true).await;
                            Outcome::Failed(error)
                        }
                    },
                }
            }
            StepKind::RouteHostname => {
                let Some(connector_id) = self
                    .ctx
                    .connector_id
                    .or(input.tunnel.as_ref().map(|t| t.id))
                else {
                    return Outcome::Skipped("No tunnel to publish through.".into());
                };
                let known = self
                    .record
                    .journal
                    .iter()
                    .find(|e| {
                        e.state != JournalState::Absent
                            && matches!(&e.intent, Intent::HostnameChoice { hostname, .. } if *hostname == address)
                    })
                    .map(|e| e.intent.clone());
                let intent = match known {
                    Some(intent) => intent,
                    None => {
                        let current = match self.ops.hostname_choice(&address).await {
                            Ok(current) => current,
                            Err(error) => return Outcome::Failed(error),
                        };
                        if current == Some(Some(connector_id)) {
                            return Outcome::Skipped("Already chosen for this tunnel.".into());
                        }
                        // Another user's choice is changed only when the plan
                        // said so and it was confirmed, and only the one the
                        // plan showed: a choice made after apply is kept.
                        let moved = input
                            .planned_choice
                            .is_some_and(|planned| planned.as_choice() != current);
                        if moved || (current.is_some() && !input.route_confirmed) {
                            return Outcome::Failed(format!(
                                "{address} has a tunnel choice that this setup would change, and \
                                 that was not confirmed. Plan again and confirm the change, or \
                                 change it under Expose your apps."
                            ));
                        }
                        Intent::HostnameChoice {
                            hostname: address.clone(),
                            connector_id,
                            previous: PreviousChoice::from_choice(current),
                        }
                    }
                };
                let Intent::HostnameChoice { previous, .. } = intent.clone() else {
                    return Outcome::Failed("The hostname choice could not be recorded.".into());
                };
                match self.begin(&intent).await {
                    Err(hold) => hold.into(),
                    Ok(Begin::Have(_)) => Outcome::Done(None),
                    Ok(Begin::Go) => match self
                        .ops
                        .route_hostname(&address, connector_id, previous.as_choice())
                        .await
                    {
                        Ok(()) => {
                            self.finish(
                                &intent.key(input.run_id),
                                Some(RunResource::HostnameChoice {
                                    hostname: address.clone(),
                                    connector_id,
                                    previous,
                                }),
                            )
                            .await;
                            Outcome::Done(None)
                        }
                        Err(error) => {
                            self.finish_failed(&intent, true).await;
                            Outcome::Failed(error)
                        }
                    },
                }
            }
            StepKind::SetDnsRecord => {
                let Some((_, ip)) = input.direct.clone() else {
                    return Outcome::Failed("No address to point the record at.".into());
                };
                self.set_dns_record(&address, ip).await
            }
            StepKind::ShowDnsRecord => {
                let Some((_, ip)) = input.direct.clone() else {
                    return Outcome::Failed("No address to point the record at.".into());
                };
                if let Some(why) = temps_core::known_proxies::origin_refusal(ip) {
                    return Outcome::Failed(format!(
                        "Temps will not ask for a record pointing {address} at {ip}: {why}"
                    ));
                }
                let wanted = format!(
                    "Add an A record for {address} pointing at {ip} where your domain's DNS is \
                     hosted"
                );
                self.set(
                    index,
                    RunStepStatus::Running,
                    Some(format!("{wanted}; waiting for it…")),
                )
                .await;
                let mut waited = Duration::ZERO;
                loop {
                    if self.ops.resolve(&address).await.contains(&ip) {
                        return Outcome::Done(Some(format!("{address} points at {ip}.")));
                    }
                    if waited >= self.timing.dns {
                        return Outcome::Stalled(format!(
                            "{wanted}, then resume this setup: it picks up where it stopped."
                        ));
                    }
                    self.ops.sleep(self.timing.poll).await;
                    waited += self.timing.poll.max(Duration::from_millis(1));
                }
            }
            StepKind::IssueCertificate => {
                let intent = Intent::Certificate {
                    domain: address.clone(),
                };
                // A record the address already had is renewed in place,
                // never journaled: undo must not delete what the run did
                // not create.
                let mut renew_existing = false;
                let resumed = self.known(&intent);
                // A worker is never sent a wildcard key: only a row named
                // like the address spares it an order.
                let listener = input.direct_listener();
                match self.ops.certificate_state(&address, listener).await {
                    // Imported, or issued before the interruption, since the
                    // run made the record: ordering would replace it.
                    Ok(CertificateState::Covered) if resumed => {
                        return Outcome::Done(Some("A certificate covers it now.".into()))
                    }
                    Ok(CertificateState::Covered) => {
                        return Outcome::Skipped("A certificate already covers it.".into())
                    }
                    Ok(CertificateState::Recorded) => renew_existing = !resumed,
                    Ok(CertificateState::Missing) => {}
                    Err(error) => return Outcome::Failed(error),
                }
                let Some(email) = input.acme_email.clone() else {
                    return Outcome::Failed(
                        "Let's Encrypt needs an email address, and your account has none. Add \
                         one to your profile, then try again."
                            .into(),
                    );
                };
                let challenge = input.certificate_challenge.as_deref().unwrap_or("http-01");
                if !renew_existing {
                    match self.begin(&intent).await {
                        Err(hold) => return hold.into(),
                        Ok(Begin::Have(_)) => {}
                        Ok(Begin::Go) => {
                            let domain_id =
                                match self.ops.start_certificate(&address, challenge).await {
                                    Ok(id) => id,
                                    Err(error) => {
                                        self.finish_failed(&intent, true).await;
                                        return Outcome::Failed(error);
                                    }
                                };
                            self.finish(
                                &intent.key(input.run_id),
                                Some(RunResource::Certificate {
                                    domain: address.clone(),
                                    domain_id: Some(domain_id),
                                }),
                            )
                            .await;
                        }
                    }
                }
                self.set(
                    index,
                    RunStepStatus::Running,
                    Some(if challenge == "dns-01" {
                        "Let's Encrypt is checking a DNS record Temps publishes for it…".into()
                    } else {
                        "Let's Encrypt is checking the domain over HTTP…".into()
                    }),
                )
                .await;
                match self
                    .ops
                    .finish_certificate(&address, &email, challenge)
                    .await
                {
                    Ok(()) if renew_existing => Outcome::Done(Some(
                        "Renewed by Let's Encrypt. The certificate's record was already there, \
                         so undoing this setup leaves it."
                            .into(),
                    )),
                    Ok(()) => Outcome::Done(Some("Issued by Let's Encrypt.".into())),
                    Err(error) => Outcome::Failed(error),
                }
            }
            StepKind::PublishEnvironmentHosts => {
                let Some(tunnel) = input.tunnel.clone() else {
                    return Outcome::Failed("No tunnel to publish environments through.".into());
                };
                let intent = Intent::EnvironmentHosts {
                    connector_id: tunnel.id,
                    name: tunnel.name.clone(),
                };
                if !self.known(&intent) {
                    match self.ops.environment_hosts(tunnel.id).await {
                        Ok(true) => {
                            return Outcome::Skipped(format!(
                                "Tunnel {} already publishes every environment.",
                                tunnel.name
                            ))
                        }
                        Ok(false) => {}
                        Err(error) => return Outcome::Failed(error),
                    }
                }
                match self.begin(&intent).await {
                    Err(hold) => hold.into(),
                    Ok(Begin::Have(_)) => Outcome::Done(None),
                    Ok(Begin::Go) => match self.ops.set_environment_hosts(tunnel.id, true).await {
                        Ok(()) => {
                            self.finish(
                                &intent.key(input.run_id),
                                Some(RunResource::EnvironmentHosts {
                                    connector_id: tunnel.id,
                                    name: tunnel.name.clone(),
                                }),
                            )
                            .await;
                            Outcome::Done(Some(format!(
                                "Every environment gets an address under tunnel {}.",
                                tunnel.name
                            )))
                        }
                        Err(error) => {
                            self.finish_failed(&intent, true).await;
                            Outcome::Failed(error)
                        }
                    },
                }
            }
            StepKind::WaitForPublication => {
                let mut waited = Duration::ZERO;
                loop {
                    match self.ops.hostname_state(&address).await {
                        Ok((state, detail)) if state == "published" => {
                            return Outcome::Done(Some(detail))
                        }
                        Ok((state, detail)) if state == "error" => return Outcome::Stalled(detail),
                        Ok((_, detail)) => {
                            if waited >= self.timing.publish {
                                return Outcome::Stalled(format!(
                                    "Not published yet: {detail} Temps keeps trying every \
                                     minute."
                                ));
                            }
                            self.set(index, RunStepStatus::Running, Some(detail)).await;
                        }
                        Err(error) => {
                            if waited >= self.timing.publish {
                                return Outcome::Stalled(format!(
                                    "Could not tell whether it is published: {error}"
                                ));
                            }
                        }
                    }
                    self.ops.sleep(self.timing.poll).await;
                    waited += self.timing.poll.max(Duration::from_millis(1));
                }
            }
            StepKind::SetAudience => {
                let Some((after, before)) = input.audience.clone() else {
                    return Outcome::Skipped("Nothing to change.".into());
                };
                let after = match self.bound_to_access(after, &address) {
                    Ok(after) => after,
                    Err(error) => return Outcome::Failed(error),
                };
                let held = match self.audience_to_change(&before, &address) {
                    Ok(held) => held,
                    Err(error) => return Outcome::Failed(error),
                };
                let intent = Intent::AddressAudience {
                    hostname: address.clone(),
                    before,
                    after: after.clone(),
                };
                if !self.known(&intent) {
                    match self.ops.address_audience(&address).await {
                        Ok(Some(current)) if current == after => {
                            return Outcome::Skipped(format!(
                                "{address} is already {}.",
                                after.describe()
                            ))
                        }
                        Ok(Some(current)) if current != held => {
                            return Outcome::Failed(format!(
                                "Who {address} is for was changed after this run started (it is \
                                 {} now), so Temps left it as it is. Plan again to change it.",
                                current.describe()
                            ))
                        }
                        Ok(_) => {}
                        Err(error) => return Outcome::Failed(error),
                    }
                }
                match self.begin(&intent).await {
                    Err(hold) => hold.into(),
                    Ok(Begin::Have(_)) => {
                        Outcome::Done(Some(format!("{address} is {}.", after.describe())))
                    }
                    Ok(Begin::Go) => {
                        // Compared again with the address locked: a choice
                        // made since the read above stays too.
                        match self
                            .ops
                            .set_address_audience(&address, &after, Some(&held))
                            .await
                        {
                            Ok(()) => {
                                let Intent::AddressAudience { before, .. } = intent.clone() else {
                                    return Outcome::Failed(
                                        "The audience could not be recorded.".into(),
                                    );
                                };
                                self.finish(
                                    &intent.key(input.run_id),
                                    Some(RunResource::AddressAudience {
                                        hostname: address.clone(),
                                        before,
                                        after: after.clone(),
                                    }),
                                )
                                .await;
                                Outcome::Done(Some(format!("{address} is {}.", after.describe())))
                            }
                            Err(error) => {
                                self.finish_failed(&intent, true).await;
                                Outcome::Failed(error)
                            }
                        }
                    }
                }
            }
            StepKind::CheckToken
            | StepKind::CreateTunnel
            | StepKind::AccessApp
            | StepKind::RedirectToHttps
            | StepKind::StandardPortsOnly
            | StepKind::ConfigureTailscaleServe
            | StepKind::SaveTailscaleCredential
            | StepKind::DefineTailscaleService
            | StepKind::WaitForServiceApproval => {
                Outcome::Failed(format!("No provider runs {kind:?} steps here."))
            }
            StepKind::SetHttpPolicy => self.record_http_policy(&address).await,
            StepKind::CheckReachability => {
                let verdict = self.ops.reachability(&address).await;
                if verdict.state == ReachState::Reachable {
                    self.record.live_url = Some(format!("https://{address}"));
                    Outcome::Done(Some(verdict.reason))
                } else {
                    Outcome::Stalled(verdict.reason)
                }
            }
        }
    }

    async fn drive(mut self, from: usize) -> RunRecord {
        self.save().await;
        for index in from..self.input.steps.len() {
            let kind = self.input.steps[index].kind;
            self.set(index, RunStepStatus::Running, None).await;
            match self.step(index, kind).await {
                Outcome::Done(detail) => self.set(index, RunStepStatus::Done, detail).await,
                Outcome::Skipped(detail) => {
                    self.set(index, RunStepStatus::Skipped, Some(detail)).await
                }
                Outcome::Stalled(reason) => {
                    self.set(index, RunStepStatus::Failed, Some(reason.clone()))
                        .await;
                    self.record.state = RunState::Waiting;
                    self.record.error = Some(reason);
                    self.save().await;
                    return self.record;
                }
                Outcome::Conflict(reason) => {
                    // Everything is kept: undoing now could put back what
                    // someone else just changed.
                    self.set(index, RunStepStatus::Failed, Some(reason.clone()))
                        .await;
                    self.record.state = RunState::Conflict;
                    self.record.error = Some(reason);
                    self.save().await;
                    return self.record;
                }
                Outcome::Failed(error) => {
                    self.set(index, RunStepStatus::Failed, Some(error.clone()))
                        .await;
                    self.record.state = RunState::Undoing;
                    self.save().await;
                    let had = !self.record.created().is_empty() || self.record.has_pending();
                    let journal_sink = RecordJournal {
                        sink: self.sink,
                        record: tokio::sync::Mutex::new(self.record.clone()),
                    };
                    let outcome = undo(
                        &mut self.record.journal,
                        self.ops,
                        self.input.run_id,
                        &journal_sink,
                    )
                    .await;
                    let failed: Vec<String> = outcome
                        .results
                        .iter()
                        .filter(|r| !r.ok)
                        .map(|r| r.label.clone())
                        .collect();
                    self.record.undo = outcome.results;
                    self.record.state = RunState::Failed;
                    self.record.error = Some(match outcome.stopped {
                        Some(Stop::Conflict(why)) => {
                            self.record.state = RunState::UndoPaused;
                            format!("{error} Undoing it stopped: {why}")
                        }
                        Some(Stop::Pending(why)) => {
                            // The reconciler resolves it; undo after that.
                            self.record.state = RunState::Recovering;
                            format!("{error} Undoing it stopped: {why}")
                        }
                        Some(Stop::Failed(why)) => format!("{error} Undoing it stopped: {why}"),
                        None if !had => error,
                        None => format!("{error} {}", rolled_back(&self.record.undo, &failed)),
                    });
                    self.save().await;
                    return self.record;
                }
            }
        }
        self.record.state = if self.record.live_url.is_some() {
            RunState::Succeeded
        } else {
            RunState::Waiting
        };
        self.save().await;
        self.record
    }
}

/// The context earlier steps left, from what the journal says they made.
fn context(input: &RunInput, journal: &[JournalEntry]) -> Context {
    let mut ctx = Context {
        provider_id: input.new_tunnel.as_ref().and_then(|t| t.provider_id),
        connector_id: None,
        access: input.access.as_ref().and_then(|access| {
            access.existing.as_ref().map(|app| AccessBinding {
                provider_id: access.provider_id,
                app_id: app.id.clone(),
                aud: app.aud.clone(),
            })
        }),
    };
    for resource in created(journal) {
        match resource {
            RunResource::DnsProvider { id, .. } => ctx.provider_id = Some(id),
            RunResource::Connector { id, .. } => ctx.connector_id = Some(id),
            RunResource::AccessApp {
                provider_id,
                id,
                aud,
                ..
            } => {
                ctx.access = Some(AccessBinding {
                    provider_id,
                    app_id: id,
                    aud,
                })
            }
            _ => {}
        }
    }
    ctx
}

/// Carry out a run. The record is saved after every change and returned
/// finished.
pub async fn execute(
    input: &RunInput,
    ops: &dyn RunOps,
    sink: &dyn RunSink,
    timing: Timing,
) -> RunRecord {
    Runner {
        input,
        ops,
        sink,
        timing,
        record: RunRecord::new(&input.steps),
        ctx: context(input, &[]),
    }
    .drive(0)
    .await
}

/// Carry on a run that stopped (waiting, or interrupted by a restart) from
/// its first step not done. Its journal must have no pending entry left:
/// the reconciler resolves those first.
pub async fn resume(
    input: &RunInput,
    mut record: RunRecord,
    ops: &dyn RunOps,
    sink: &dyn RunSink,
    timing: Timing,
) -> RunRecord {
    let from = record
        .steps
        .iter()
        .position(|s| !matches!(s.status, RunStepStatus::Done | RunStepStatus::Skipped))
        .unwrap_or(record.steps.len());
    for step in record.steps.iter_mut().skip(from) {
        step.status = RunStepStatus::Pending;
        step.detail = None;
    }
    record.state = RunState::Running;
    record.error = None;
    record.live_url = None;
    let ctx = context(input, &record.journal);
    Runner {
        input,
        ops,
        sink,
        timing,
        record,
        ctx,
    }
    .drive(from)
    .await
}

/// What detaching an address the run attached found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainDetach {
    Detached,
    /// No such address any more: it was removed already.
    Gone,
    /// It belongs to another project or environment now, and was left as
    /// it is: an ID shows which row the run created, not who owns it now.
    Moved,
    /// It holds another hostname now, and was left as it is.
    Renamed,
}

/// Where undo binds an address when it puts back who it is for.
enum Binding {
    /// As it was before the run: that worker still serves it, or it was
    /// bound to no worker.
    AsBefore,
    /// To the worker it is bound to now, the earlier one no longer serving
    /// it: why.
    Current(String),
    /// Nowhere it would answer: no worker serves it. Why.
    Nowhere(String),
    /// Left as it is now: the Access app that signed people in to it before
    /// the run does not any more ([`ACCESS_APP_GONE`]).
    SignInGone,
}

/// Why undo leaves who an address is for as it is, instead of putting it back
/// behind a sign-in nobody could pass.
pub const ACCESS_APP_GONE: &str = "the Cloudflare Access app that signed people in to it before \
                                   this run no longer does, so putting that sign-in back would \
                                   let nobody in; set the address up again to protect it";

/// Why undo binds an address to the worker it is on now, not the earlier one.
pub const EARLIER_WORKER_GONE: &str =
    "the earlier worker no longer serves this address, so it stays on the worker that does";

/// Whether `audience` admits people through a Cloudflare Access app that no
/// longer signs anyone in to `hostname`: undoing the setup that created the
/// app deleted it, or someone did in Cloudflare. The address would then deny
/// everyone.
async fn sign_in_gone(
    ops: &dyn RunOps,
    audience: &AddressAudience,
    hostname: &str,
) -> Result<bool, String> {
    let Some(access) = &audience.gate_access else {
        return Ok(false);
    };
    for provider in ops.providers() {
        if let Some(signs_in) = provider.signs_in(access, hostname).await? {
            return Ok(!signs_in);
        }
    }
    Ok(false)
}

/// Putting back who an address was for only while it would still answer: its
/// Access app still signs people in (ADR 065 D9), and the worker it was bound
/// to (a Serve or Service address moved between workers, D4) still serves
/// it. Otherwise the address stays on the worker that does, or, when none
/// does, nothing is changed.
async fn restored_binding(
    ops: &dyn RunOps,
    hostname: &str,
    before: &AddressAudience,
    after: &AddressAudience,
) -> Result<Binding, String> {
    if sign_in_gone(ops, before, hostname).await? {
        return Ok(Binding::SignInGone);
    }
    let Some(earlier) = serving_worker(before) else {
        return Ok(Binding::AsBefore);
    };
    if after.private_node_id == Some(earlier) {
        return Ok(Binding::AsBefore);
    }
    if worker_serves(ops, earlier, hostname).await? {
        return Ok(Binding::AsBefore);
    }
    match after.private_node_id {
        Some(now) if worker_serves(ops, now, hostname).await? => {
            Ok(Binding::Current(EARLIER_WORKER_GONE.to_string()))
        }
        _ => Ok(Binding::Nowhere(format!(
            "no worker serves {hostname} now: the one it was bound to before this run does not \
             any more, and binding it there would leave it answering nowhere."
        ))),
    }
}

/// Whether worker `node` serves `hostname`, as far as any provider knows.
async fn worker_serves(ops: &dyn RunOps, node: i32, hostname: &str) -> Result<bool, String> {
    for provider in ops.providers() {
        if let Some(serves) = provider.serves_on(node, hostname).await? {
            return Ok(serves);
        }
    }
    // No provider has a say in how it is reached.
    Ok(true)
}

/// The worker an address answers through with a Serve entry; `None` when it
/// answers some other way.
fn serving_worker(audience: &AddressAudience) -> Option<i32> {
    let through_serve = matches!(
        audience.private_via.as_deref(),
        Some("tailscale_serve" | "tailscale_service")
    );
    audience.private_node_id.filter(|_| through_serve)
}

/// What this run changed about who an address is for, and so where the
/// address goes when that is undone.
struct ChangedAudience {
    /// Its journal entry.
    index: usize,
    before: AddressAudience,
    after: AddressAudience,
    /// The user said to put it back whatever it holds now.
    checked: bool,
}

/// An address a Serve entry serves, as its run's journal knows it.
struct ServedAddress<'a> {
    hostname: &'a str,
    changed: Option<&'a ChangedAudience>,
    /// The run attached the address itself, so undo removes it.
    attached_here: bool,
    changed_at: temps_core::DBDateTime,
    address_ids: &'a [String],
}

/// Whether an address can lose the Serve entry it answers through.
enum LastEntry {
    /// Something else serves it, or it goes too: undo the entry.
    Release,
    /// It would answer nowhere: why.
    Strands(String),
    /// Who it is for changed since the run, so where it goes is for the user
    /// to say before the entry goes: what it holds now.
    AskFirst(String),
    /// It is not this run's any more and still answers through the entry.
    Moved,
}

/// ADR 065 D4: whether taking `serve` off its worker leaves an address
/// answering nowhere. Asked before anything is removed, because the entry
/// cannot be put back after.
///
/// It does when only this run uses the entry, the address answers through it
/// now, and undoing the rest of the run leaves the address on that worker (it
/// was there before the run, or a setup undone earlier left it) or sends it
/// to one that does not serve it.
async fn last_entry(
    ops: &dyn RunOps,
    provider: &dyn ProviderRun,
    run_id: i32,
    serve: &RunResource,
    address: ServedAddress<'_>,
) -> Result<LastEntry, String> {
    let RunResource::TailscaleServe {
        node_id, node_name, ..
    } = serve
    else {
        return Ok(LastEntry::Release);
    };
    let hostname = address.hostname;
    let Some(now) = ops.address_audience(hostname).await? else {
        let moved = provider.serves_moved_address(serve).await?
            && provider.last_to_use(run_id, serve).await?;
        return Ok(if moved {
            LastEntry::Moved
        } else {
            LastEntry::Release
        });
    };
    if serving_worker(&now) != Some(*node_id) || !provider.last_to_use(run_id, serve).await? {
        return Ok(LastEntry::Release);
    }
    // Undo keeps the address as it is now while a later setup serves it.
    let stays = provider
        .serves_address(run_id, hostname, address.changed_at, address.address_ids)
        .await?
        .is_some();
    let goes_to = match address.changed {
        _ if stays => &now,
        _ if address.attached_here => return Ok(LastEntry::Release),
        Some(changed) if changed.checked || now == changed.after => &changed.before,
        Some(changed) if now != changed.before => {
            return Ok(LastEntry::AskFirst(now.describe()));
        }
        _ => &now,
    };
    // Undo leaves it where it is rather than behind a sign-in that is gone.
    let goes_to = if sign_in_gone(ops, goes_to, hostname).await? {
        &now
    } else {
        goes_to
    };
    let answers = match serving_worker(goes_to) {
        None => true,
        Some(worker) => worker != *node_id && worker_serves(ops, worker, hostname).await?,
    };
    Ok(if answers {
        LastEntry::Release
    } else {
        LastEntry::Strands(format!(
            "{hostname} answers through {node_name}'s Serve entry, and undoing the rest of this run would leave it there or send it to a worker that does not serve it, so without the entry it would answer nowhere. The entry and everything this run did before it were left as they are. Set {hostname} up on another worker, make it public, or remove it from the project's domains, then undo again."
        ))
    })
}

/// Why undo keeps the Serve entry of an address that moved away since. Taking
/// it off later is `serve_entries::retire_unused`'s.
pub const SERVES_MOVED_ADDRESS: &str = "the address was moved to another project or environment since this run set it up, and still answers through this entry; Temps takes the entry off once the address no longer uses it";

/// Why undo keeps an address that moved away since the run attached it.
pub const ADDRESS_MOVED: &str = "it was moved to another project or environment since this run attached it, so it is no longer this run's to remove";

/// What tells a run's own address from another under the same name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunAddress {
    /// The custom domain the run's steps name: one it attached, or served.
    /// Without one, the address is told by the id the run recorded when it
    /// started, or, when it recorded none, by `changed_at`.
    pub id: Option<i32>,
    /// When the run first changed the address.
    pub changed_at: temps_core::DBDateTime,
    /// Undo took the address off already, so its absence says nothing about
    /// who answers under the name.
    pub detached: bool,
}

/// Why an address is no longer the run's, so undo keeps what it answers
/// through: its certificate, DNS record, tunnel choice and edge rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotOurs {
    /// It belongs to another project or environment.
    Moved,
    /// It was removed and attached again.
    Reattached,
    /// Something that is not a custom domain answers under the name.
    OtherUse,
}

impl NotOurs {
    pub fn why(self) -> &'static str {
        match self {
            Self::Moved => "the address belongs to another project or environment since this run, and still needs it",
            Self::Reattached => {
                "the address was removed and attached again since this run, and still needs it"
            }
            Self::OtherUse => "something else on this Temps instance answers under the address now, and still needs it",
        }
    }

    /// Whether the custom domain under the name is another one than the
    /// run's, so nothing the run changed on the domain itself is there.
    fn another_domain(self) -> bool {
        matches!(self, Self::Moved | Self::Reattached)
    }
}

/// The address a resource exists for, when that address stops answering, or
/// answers differently, without it. The address itself and the choices on it
/// are settled when it is detached.
fn answers_through(resource: &RunResource) -> Option<&str> {
    match resource {
        RunResource::Certificate { domain, .. } => Some(domain),
        RunResource::DnsRecord { hostname, .. }
        | RunResource::DnsChange { hostname, .. }
        | RunResource::HostnameChoice { hostname, .. }
        | RunResource::EdgeRule { hostname, .. } => Some(hostname),
        _ => None,
    }
}

/// The address a choice was made on, for a choice held by the custom domain
/// itself: who it is for, and what it answers besides HTTPS.
fn choice_on(resource: &RunResource) -> Option<&str> {
    match resource {
        RunResource::AddressAudience { hostname, .. }
        | RunResource::HttpPolicy { hostname, .. } => Some(hostname),
        _ => None,
    }
}

/// Why undo keeps an address renamed since the run attached it.
pub const ADDRESS_RENAMED: &str = "it was renamed since this run attached it, so it is no longer \
                                   the address this run made";

/// How undo settled an address this run attached, which the choices made
/// on it follow.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AddressSettled {
    Removed,
    Kept(String),
    Failed(String),
}

/// What undoing a certificate record did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CertificateUndo {
    /// Deleted, or already gone.
    Removed,
    /// Left in place on purpose, for the reason given: Temps cannot show it
    /// is still the record the run created. Retrying would decide the same.
    Kept(String),
}

/// Why undo stopped before the oldest entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// An entry whose outcome Temps cannot tell yet.
    Pending(String),
    /// A record someone else changed after this run wrote it.
    Conflict(String),
    /// A check undo needed could not be made.
    Failed(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UndoOutcome {
    pub results: Vec<UndoResult>,
    /// Set when undo stopped: nothing older than that entry was touched.
    pub stopped: Option<Stop>,
}

/// Why undo leaves the DNS account a run connected, and the zones it lets
/// Temps manage, as they are.
///
/// From the moment they exist anything may rely on them: other tunnels,
/// records of other projects, certificate renewals, zones added later. What
/// does is never fully known, and deleting an account takes its zones and
/// its token with it, so only a person removes them. The reason names nothing
/// that uses them: whoever reads the run may not be allowed to see that.
fn stays_connected(resource: &RunResource) -> Option<&'static str> {
    match resource {
        RunResource::DnsProvider { .. } => Some(
            "other tunnels, DNS records and certificates can use it. If nothing does, remove it \
             under DNS providers",
        ),
        RunResource::ManagedDomain { .. } => Some(
            "other tunnels, DNS records and certificates can use it. If nothing does, stop \
             managing it under DNS providers",
        ),
        RunResource::AutoManageEnabled { .. } => Some(
            "other tunnels, DNS records and certificates can rely on it. If nothing does, turn it \
             off under DNS providers",
        ),
        _ => None,
    }
}

pub(crate) fn undo_conflict_message(entry: &JournalEntry) -> String {
    match &entry.intent {
        Intent::Connector { name } => format!(
            "Tunnel {name} now also publishes {}, which this run did not set up (sync published \
             them through the tunnel's automatic publishing). Removing the tunnel takes them \
             off the internet. Temps did not touch it, nor anything this run did before it. \
             Keep the tunnel, or remove it anyway.",
            entry.conflict.as_deref().unwrap_or("other hostnames")
        ),
        Intent::AccessApp { name, .. } => format!(
            "Access app {name} was edited in Cloudflare after this run created it ({}). Temps \
             did not touch it, nor anything this run did before it. Keep it (undo leaves the \
             app as it is now), or delete it anyway.",
            entry.conflict.as_deref().unwrap_or("its policies changed")
        ),
        Intent::EdgeRule {
            hostname, purpose, ..
        } => format!(
            "The {} was changed in Cloudflare after this run added it ({}). Temps did not \
             touch it, nor anything this run did before it. Keep it (undo leaves the rule as it \
             is now), or delete it anyway.",
            purpose.describe(hostname),
            entry.conflict.as_deref().unwrap_or("what it does changed")
        ),
        Intent::DnsRecord { .. } => format!(
            "{} now holds {}, which this run did not write. Temps never deletes a record \
             without this run's marker, so it did not touch it, nor anything this run did \
             before it. Keep it to carry on with the rest.",
            entry.intent.describe(),
            entry.conflict.as_deref().unwrap_or("something else")
        ),
        Intent::TailscaleServe {
            node_name,
            hostname,
            ..
        } => format!(
            "Temps did not take {hostname} off {node_name}: {}. It never removes Serve \
             configuration it did not write, so it touched nothing there, nor anything this run \
             did before it. Keep it to forget Temps' Serve entry and leave {node_name} as it is, \
             then undo carries on.",
            entry
                .conflict
                .as_deref()
                .unwrap_or("its Serve config holds something else")
        ),
        // The question itself: delete it, or what keeps it (ADR 065 D4).
        Intent::TailscaleService { name, .. } => entry
            .conflict
            .clone()
            .unwrap_or_else(|| format!("Temps stopped at `{name}`. Keep it, or delete it.")),
        _ => format!(
            "{} was changed by someone else after this run set it: it is now {}. Temps did not \
             touch it, nor anything this run did before it. Keep that value, or restore what \
             was there before this run.",
            entry.intent.describe(),
            entry.conflict.as_deref().unwrap_or("something else")
        ),
    }
}

/// Every hostname a journal's steps name: what the run itself set up.
fn journaled_hostnames(journal: &[JournalEntry]) -> std::collections::BTreeSet<String> {
    journal
        .iter()
        .filter_map(|e| intent_hostname(&e.intent))
        .collect()
}

/// The address an intent is about, in canonical form.
fn intent_hostname(intent: &Intent) -> Option<String> {
    let hostname = match intent {
        Intent::CustomDomain { domain, .. } | Intent::Certificate { domain } => domain,
        Intent::HostnameChoice { hostname, .. }
        | Intent::DnsRecord { hostname, .. }
        | Intent::DnsChange { hostname, .. }
        | Intent::AddressAudience { hostname, .. }
        | Intent::AccessApp { hostname, .. }
        | Intent::EdgeRule { hostname, .. }
        | Intent::HttpPolicy { hostname, .. }
        | Intent::TailscaleServe { hostname, .. } => hostname,
        _ => return None,
    };
    Some(hostname.trim_end_matches('.').to_ascii_lowercase())
}

/// The ids of the addresses named `hostname` that this run's journal
/// records: one it attached, and one it set Serve up for.
fn journaled_address_ids(journal: &[JournalEntry], hostname: &str) -> Vec<String> {
    let wanted = hostname.trim_end_matches('.').to_ascii_lowercase();
    let mut ids: Vec<String> = journal
        .iter()
        .filter_map(|entry| match entry.resource.as_ref()? {
            RunResource::CustomDomain { id, domain }
                if domain.trim_end_matches('.').eq_ignore_ascii_case(&wanted) =>
            {
                Some(temps_core::worker_ingress::private_address_id(true, *id))
            }
            RunResource::TailscaleServe {
                address_id,
                hostname,
                ..
            } if hostname.trim_end_matches('.').eq_ignore_ascii_case(&wanted) => {
                Some(address_id.clone())
            }
            _ => None,
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// When this run first changed each address it journaled: the earliest
/// applied time (or start of a write, for one resolved later) among its
/// entries for that address, never when the run was created. A run that
/// paused and resumed changed nothing while it waited, so a setup made in
/// between came before its changes. Read before undo touches any entry.
/// The earliest time is taken so a doubt counts another setup as later and
/// keeps what that setup uses.
fn first_changed(
    journal: &[JournalEntry],
) -> std::collections::BTreeMap<String, temps_core::DBDateTime> {
    let mut first: std::collections::BTreeMap<String, temps_core::DBDateTime> =
        std::collections::BTreeMap::new();
    for entry in journal {
        if entry.state == JournalState::Conflict && entry.unwritten {
            continue;
        }
        let Some(hostname) = intent_hostname(&entry.intent) else {
            continue;
        };
        let at = entry
            .pending_since
            .map_or(entry.at, |since| since.min(entry.at));
        first
            .entry(hostname)
            .and_modify(|earliest| *earliest = (*earliest).min(at))
            .or_insert(at);
    }
    first
}

/// How undo looks an address up: one name whatever its spelling.
fn address_key(hostname: &str) -> String {
    hostname.trim_end_matches('.').to_ascii_lowercase()
}

/// Mark the entry at `index` in conflict with `current` and stop there.
pub(crate) fn pause(
    entry: &mut JournalEntry,
    current: String,
    now: temps_core::DBDateTime,
) -> Stop {
    entry.state = JournalState::Conflict;
    entry.unwritten = false;
    entry.conflict = Some(current);
    entry.at = now;
    Stop::Conflict(undo_conflict_message(entry))
}

/// Remove what a run created and put back what it changed, newest first,
/// marking each in the journal. Pre-existing resources are never in it.
///
/// - A created record is removed only while it still holds what this run
///   wrote, with its marker; a changed one goes back only while it still
///   holds exactly this run's *after*. No other DNS record is touched:
///   the records sync published for a tunnel carry sync's marker and go
///   with the connector ([`RunOps::delete_tunnel`]).
/// - A tunnel this run created is checked for hostnames sync published on
///   it that the run never journaled; then marked `deleting`, journaled,
///   and only then removed. One the user chose to keep keeps the DNS
///   provider and zone it depends on too.
/// - Anything Temps cannot account for (still pending, changed by someone
///   else, a tunnel serving more) stops undo there, so nothing older is
///   undone past it. So does a tunnel that could not be removed, since the
///   older steps (its DNS provider) are what removing it needs.
/// - Any other failed removal is reported and the rest still attempted.
pub async fn undo(
    journal: &mut [JournalEntry],
    ops: &dyn RunOps,
    run_id: i32,
    sink: &dyn JournalSink,
) -> UndoOutcome {
    let now = chrono::Utc::now();
    let mut results = Vec::new();
    let stop = |results: Vec<UndoResult>, stop: Stop| UndoOutcome {
        results,
        stopped: Some(stop),
    };
    // Stopping at a resource that could not be undone names it among the
    // results, with why, as well as in the run's error.
    let stop_at = |mut results: Vec<UndoResult>, resource: &RunResource, why: Stop| {
        if let Stop::Failed(error) = &why {
            results.push(UndoResult::failed(
                resource.clone(),
                format!("Could not undo {}", resource.describe()),
                error.clone(),
            ));
        }
        stop(results, why)
    };
    let journaled = journaled_hostnames(journal);
    let changed = first_changed(journal);
    // The run's own address ids per address, read before undo touches any
    // entry.
    let own_address_ids: std::collections::BTreeMap<String, Vec<String>> = journaled
        .iter()
        .map(|hostname| (hostname.clone(), journaled_address_ids(journal, hostname)))
        .collect();
    // An address no entry names (never expected) counts from the run's
    // earliest change, so a doubt keeps what another setup uses.
    let earliest_change = changed.values().min().copied();
    // Addresses this run attached itself: undo removes them, so their
    // audience is never put back first (a private one would be public in
    // between).
    let attached_here: std::collections::BTreeSet<String> = journal
        .iter()
        .filter(|e| e.state == JournalState::Done)
        .filter_map(|e| match &e.resource {
            Some(RunResource::CustomDomain { domain, .. }) => Some(domain.clone()),
            _ => None,
        })
        .collect();
    // Who it changed addresses to be for, by hostname: what each goes back
    // to decides whether it can lose its Serve entry. Several changes of one
    // address go back to what the first one found.
    let mut audiences: std::collections::BTreeMap<String, ChangedAudience> =
        std::collections::BTreeMap::new();
    for (index, entry) in journal.iter().enumerate() {
        if entry.state != JournalState::Done {
            continue;
        }
        let Some(RunResource::AddressAudience {
            hostname,
            before,
            after,
        }) = &entry.resource
        else {
            continue;
        };
        let checked = entry.undo_decision == Some(Decision::Overwrite);
        audiences
            .entry(address_key(hostname))
            .and_modify(|changed| {
                changed.index = index;
                changed.after = after.clone();
                changed.checked = checked;
            })
            .or_insert_with(|| ChangedAudience {
                index,
                before: before.clone(),
                after: after.clone(),
                checked,
            });
    }
    // How detaching each attached address went, and the choices that go
    // with it until then: those are reported once the address is gone, or
    // as not undone when it could not be detached.
    let mut detached: std::collections::BTreeMap<String, AddressSettled> =
        std::collections::BTreeMap::new();
    // Addresses something else still serves through what undo kept.
    let mut kept_addresses: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    // Whether each address this run set up is still its own, and why not:
    // what an address in other hands answers through stays.
    let mut not_ours: std::collections::BTreeMap<String, Option<NotOurs>> =
        std::collections::BTreeMap::new();
    let served_ids = journal.iter().filter_map(|e| match &e.resource {
        Some(RunResource::TailscaleServe {
            address_id,
            hostname,
            ..
        }) => {
            let (kind, id) = address_id.split_once(':')?;
            let id = id.parse().ok().filter(|_| kind == "custom")?;
            Some((address_key(hostname), id))
        }
        _ => None,
    });
    let attached = journal.iter().filter_map(|e| match &e.resource {
        Some(RunResource::CustomDomain { id, domain }) => Some((address_key(domain), *id)),
        _ => None,
    });
    let address_ids: std::collections::BTreeMap<String, i32> = served_ids.chain(attached).collect();
    // Addresses an earlier undo of this run took off.
    let taken_off: std::collections::BTreeSet<String> = journal
        .iter()
        .filter(|e| e.state == JournalState::Absent)
        .filter_map(|e| match &e.resource {
            Some(RunResource::CustomDomain { domain, .. }) => Some(address_key(domain)),
            _ => None,
        })
        .collect();
    let of_run =
        |key: &str, detached: &std::collections::BTreeMap<String, AddressSettled>| RunAddress {
            id: address_ids.get(key).copied(),
            changed_at: changed.get(key).copied().or(earliest_change).unwrap_or(now),
            detached: taken_off.contains(key)
                || detached.iter().any(|(host, settled)| {
                    address_key(host) == key && *settled == AddressSettled::Removed
                }),
        };
    // Addresses already asked about whether something else serves them.
    let mut asked: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut with_address: std::collections::BTreeMap<String, Vec<(usize, RunResource, String)>> =
        std::collections::BTreeMap::new();
    for index in (0..journal.len()).rev() {
        let entry = &mut journal[index];
        let resource = match entry.state {
            JournalState::Absent | JournalState::Kept => continue,
            // Temps wrote nothing there.
            JournalState::Conflict if entry.unwritten => continue,
            JournalState::Conflict => {
                return stop(results, Stop::Conflict(undo_conflict_message(entry)))
            }
            JournalState::Pending => match resolve_pending(entry, ops, run_id, now).await {
                Resolution::Done => match entry.resource.clone() {
                    Some(resource) => resource,
                    None => continue,
                },
                Resolution::Absent => continue,
                Resolution::Pending if entry.deleting => {
                    let what = ops
                        .providers()
                        .iter()
                        .find(|p| p.owns(&entry.intent))
                        .and_then(|p| p.waiting_for(&entry.intent))
                        .unwrap_or_else(|| format!("{} to be removed", entry.intent.describe()));
                    return stop(
                        results,
                        Stop::Pending(format!(
                            "Waiting for {what}; undo carries on once it is{}.",
                            entry
                                .conflict
                                .as_deref()
                                .map(|e| format!(" ({e})"))
                                .unwrap_or_default()
                        )),
                    );
                }
                Resolution::Pending => {
                    return stop(
                        results,
                        Stop::Pending(format!(
                            "{} Undo continues once it can tell.",
                            wait_message(entry, now).replace("; resume once it has", "")
                        )),
                    )
                }
                Resolution::Conflict => {
                    return stop(results, Stop::Conflict(undo_conflict_message(entry)))
                }
            },
            JournalState::Done => match entry.resource.clone() {
                Some(resource) => resource,
                None => continue,
            },
        };
        if let Some(why) = stays_connected(&resource) {
            entry.state = JournalState::Kept;
            entry.at = now;
            results.push(UndoResult::kept(
                resource.clone(),
                format!("Kept {}", resource.describe()),
                why,
            ));
            continue;
        }
        let checked = entry.undo_decision == Some(Decision::Overwrite);
        // Asked before anything of an address goes, and for the tunnel it
        // may answer through: the address itself is older than most of what
        // it needs, so finding out when detaching it would be too late.
        let asks_about: Vec<String> = match &resource {
            RunResource::Connector { .. } if !entry.deleting && !checked => {
                journaled.iter().cloned().collect()
            }
            _ if entry.deleting => Vec::new(),
            // A choice on an address this run attached goes with it, by its id.
            resource => answers_through(resource)
                .or_else(|| choice_on(resource).filter(|host| !attached_here.contains(*host)))
                .map(address_key)
                .into_iter()
                .collect(),
        };
        for key in asks_about {
            // Asked again while it is the run's: it can change hands between
            // two steps of an undo.
            if matches!(not_ours.get(&key), Some(Some(_))) {
                continue;
            }
            match ops.address_not_ours(&key, &of_run(&key, &detached)).await {
                Ok(why) => {
                    not_ours.insert(key, why);
                }
                Err(error) => {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Temps could not tell whether {key} still belongs to this run, so it \
                             left {} and everything this run did before it: {error} Undo again \
                             to retry.",
                            resource.describe()
                        )),
                    )
                }
            }
        }
        if !entry.deleting {
            let asked_of = |host: &str| not_ours.get(&address_key(host)).copied().flatten();
            let other = answers_through(&resource).and_then(asked_of).or_else(|| {
                choice_on(&resource)
                    .and_then(asked_of)
                    .filter(|other| other.another_domain())
            });
            if let Some(other) = other {
                entry.state = JournalState::Kept;
                entry.at = now;
                results.push(UndoResult::kept(
                    resource.clone(),
                    match &resource {
                        RunResource::Certificate { domain, .. } => {
                            format!("Kept the certificate record for {domain}")
                        }
                        other => format!("Kept {}", other.describe()),
                    },
                    other.why(),
                ));
                continue;
            }
        }
        // A provider's own resource is undone, or checked, by the provider
        // (ADR-117 D3).
        let provider = ops
            .providers()
            .into_iter()
            .find(|p| p.owns_resource(&resource));
        if let Some(provider) = &provider {
            if let RunResource::TailscaleServe { hostname, .. } = &resource {
                if !entry.deleting {
                    let key = address_key(hostname);
                    let address = ServedAddress {
                        hostname,
                        changed: audiences.get(&key),
                        attached_here: attached_here.iter().any(|h| address_key(h) == key),
                        changed_at: changed
                            .get(&key)
                            .copied()
                            .or(earliest_change)
                            .unwrap_or(now),
                        address_ids: own_address_ids.get(&key).map_or(&[], Vec::as_slice),
                    };
                    let asked_first = address.changed.map(|c| c.index);
                    match last_entry(ops, provider.as_ref(), run_id, &resource, address).await {
                        Ok(LastEntry::Release) => {}
                        Ok(LastEntry::Strands(why)) => {
                            return stop_at(results, &resource, Stop::Failed(why))
                        }
                        Ok(LastEntry::AskFirst(now_is)) => {
                            let audience = asked_first.unwrap_or(index);
                            return stop(results, pause(&mut journal[audience], now_is, now));
                        }
                        Ok(LastEntry::Moved) => {
                            entry.state = JournalState::Kept;
                            entry.at = now;
                            results.push(UndoResult::kept(
                                resource.clone(),
                                format!("Kept {}", resource.describe()),
                                SERVES_MOVED_ADDRESS,
                            ));
                            continue;
                        }
                        Err(error) => {
                            return stop_at(
                                results,
                                &resource,
                                Stop::Failed(format!(
                                    "Temps could not tell whether {hostname} would still answer \
                                     somewhere without this Serve entry, so it removed nothing \
                                     from there on: {error} Undo again to retry."
                                )),
                            )
                        }
                    }
                }
            }
            match provider.undo(entry, &resource, run_id, now).await {
                ProviderUndo::Engine => {}
                ProviderUndo::Settled(result) => {
                    if let Some(result) = result {
                        results.push(*result);
                    }
                    continue;
                }
                ProviderUndo::KeptWithAddress { result, hostname } => {
                    let why = result.kept.clone().unwrap_or_default();
                    kept_addresses.insert(hostname, why);
                    results.push(*result);
                    continue;
                }
                ProviderUndo::Stop(why) => return stop_at(results, &resource, why),
                ProviderUndo::RecordThenStop { then, unrecorded } => {
                    if let Err(error) = sink.save_journal(journal).await {
                        return stop_at(
                            results,
                            &resource,
                            Stop::Failed(format!(
                                "{unrecorded}, but Temps could not record that: {error} Undo \
                                 again to carry on."
                            )),
                        );
                    }
                    return stop(results, then);
                }
            }
            match provider.check_undo(&resource, checked).await {
                UndoCheck::Remove => {}
                UndoCheck::Gone => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                UndoCheck::Left(label) => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    results.push(UndoResult::kept(resource.clone(), label.clone(), label));
                    continue;
                }
                UndoCheck::Changed(now_is) => return stop(results, pause(entry, now_is, now)),
                UndoCheck::Unreadable(why) => {
                    return stop_at(results, &resource, Stop::Failed(why))
                }
            }
        }
        // An address a later setup still serves stays, with who it is for
        // and how it answers, whatever this pass or an earlier attempt of
        // it settled: asked once per address, under the undo's claim. One
        // only an earlier setup serves gets back what it had before.
        if let RunResource::CustomDomain {
            domain: hostname, ..
        }
        | RunResource::Certificate {
            domain: hostname, ..
        }
        | RunResource::AddressAudience { hostname, .. }
        | RunResource::HttpPolicy { hostname, .. } = &resource
        {
            if !kept_addresses.contains_key(hostname) && asked.insert(hostname.clone()) {
                let changed_at = changed
                    .get(&hostname.trim_end_matches('.').to_ascii_lowercase())
                    .copied()
                    .or(earliest_change)
                    .unwrap_or(now);
                let address_ids = own_address_ids
                    .get(&hostname.trim_end_matches('.').to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_default();
                for provider in ops.providers() {
                    match provider
                        .serves_address(run_id, hostname, changed_at, &address_ids)
                        .await
                    {
                        Ok(None) => {}
                        Ok(Some(why)) => {
                            kept_addresses.insert(hostname.clone(), why);
                            break;
                        }
                        Err(error) => {
                            return stop_at(
                                results,
                                &resource,
                                Stop::Failed(format!(
                                    "Temps could not tell whether something else still serves \
                                     {hostname}, so it left it and everything this run did \
                                     before it: {error} Undo again to retry."
                                )),
                            )
                        }
                    }
                }
            }
        }
        match &resource {
            // The choice goes with the address this undo removes: settled
            // and reported once the address is detached, never before.
            RunResource::HttpPolicy { hostname, .. }
            | RunResource::AddressAudience { hostname, .. }
                if attached_here.contains(hostname) =>
            {
                let label = match &resource {
                    RunResource::HttpPolicy { after, .. } => format!(
                        "Removed {hostname}'s HTTP choice ({}) with the address",
                        after.describe()
                    ),
                    _ => format!("Removed who {hostname} is for with the address"),
                };
                match detached.get(hostname) {
                    Some(settled) => {
                        results.push(with_detached_address(
                            entry,
                            resource.clone(),
                            label,
                            hostname,
                            settled,
                            now,
                        ));
                    }
                    None => with_address.entry(hostname.clone()).or_default().push((
                        index,
                        resource.clone(),
                        label,
                    )),
                }
                continue;
            }
            // Something else still serves the address through what undo
            // kept: who it is for and how it answers stay, whoever attached
            // it.
            RunResource::HttpPolicy { hostname, .. }
            | RunResource::AddressAudience { hostname, .. }
                if kept_addresses.contains_key(hostname) =>
            {
                entry.state = JournalState::Kept;
                entry.at = now;
                let why = kept_addresses.get(hostname).cloned().unwrap_or_default();
                results.push(UndoResult::kept(
                    resource.clone(),
                    format!("Kept {} with {hostname}", resource.describe()),
                    why,
                ));
                continue;
            }
            // Its certificate too: a worker serves the address with it.
            RunResource::Certificate { domain, .. } if kept_addresses.contains_key(domain) => {
                entry.state = JournalState::Kept;
                entry.at = now;
                let why = kept_addresses.get(domain).cloned().unwrap_or_default();
                results.push(UndoResult::kept(
                    resource.clone(),
                    format!("Kept the certificate record for {domain}"),
                    why,
                ));
                continue;
            }
            RunResource::DnsRecord {
                hostname,
                record_type,
                content,
                ..
            } => match ops.read_dns_record(hostname, record_type).await {
                Ok(Some(record))
                    if record.managed
                        && record.run_id == Some(run_id)
                        && content.as_ref().is_none_or(|c| *c == record.content) => {}
                // Only its proxy flag changed since this run wrote it (the
                // proxy switched at the provider): still this run's record,
                // taken back so it is removed or restored like the rest.
                Ok(Some(record))
                    if record.proxy_toggled_run_id == Some(run_id)
                        && content.as_ref().is_none_or(|c| *c == record.content) =>
                {
                    if let Err(error) = ops.reclaim_dns_record(hostname, record_type, run_id).await
                    {
                        return stop_at(
                            results,
                            &resource,
                            Stop::Failed(format!(
                                "The {record_type} record for {hostname} is the one this run \
                                 wrote with its proxy switched since, but Temps could not take \
                                 it back, so it touched nothing from there on: {error} Undo \
                                 again to retry."
                            )),
                        );
                    }
                }
                // Gone already: nothing to remove.
                Ok(None) => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(other) => {
                    return stop(results, pause(entry, describe_record(other.as_ref()), now))
                }
                Err(error) => {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Temps could not read the {record_type} record for {hostname} to \
                             check it still holds what this run wrote, so it touched nothing \
                             from there on: {error} Undo again to retry."
                        )),
                    )
                }
            },
            RunResource::DnsChange {
                hostname,
                record_type,
                before,
                after,
                ..
            } if !checked => match ops.read_dns_record(hostname, record_type).await {
                Ok(Some(record)) if holds_this_run(&record, after, run_id) => {}
                // Only its proxy flag changed since this run wrote it (the
                // proxy switched at the provider): still this run's record,
                // taken back so it is removed or restored like the rest.
                Ok(Some(record))
                    if record.proxy_toggled_run_id == Some(run_id) && record.content == *after =>
                {
                    if let Err(error) = ops.reclaim_dns_record(hostname, record_type, run_id).await
                    {
                        return stop_at(
                            results,
                            &resource,
                            Stop::Failed(format!(
                                "The {record_type} record for {hostname} is the one this run \
                                 wrote with its proxy switched since, but Temps could not take \
                                 it back, so it touched nothing from there on: {error} Undo \
                                 again to retry."
                            )),
                        );
                    }
                }
                // An earlier undo put it back already.
                Ok(Some(record)) if record.content == before.content => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(other) => {
                    return stop(results, pause(entry, describe_record(other.as_ref()), now))
                }
                Err(error) => {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Temps could not read the {record_type} record for {hostname} to \
                             check it still holds what this run wrote, so it touched nothing \
                             from there on: {error} Undo again to retry."
                        )),
                    )
                }
            },
            // A recorded choice goes back only while the address still
            // holds the one this run recorded; a later choice is the
            // user's and stays (ADR 070 D2).
            RunResource::HttpPolicy {
                hostname,
                before,
                after,
            } if !checked => match ops.http_policy(hostname).await {
                Ok(Some(current)) if current == Some(*after) => {}
                Ok(Some(current)) if current == *before => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(None) => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(Some(current)) => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    let why = "it was chosen again after this run";
                    results.push(UndoResult::kept(
                        resource.clone(),
                        format!("Left {hostname} at {}: {why}", policy_text(current)),
                        why,
                    ));
                    continue;
                }
                Err(error) => {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Temps could not read what {hostname} answers to check it still \
                             holds the choice this run recorded, so it touched nothing from \
                             there on: {error} Undo again to retry."
                        )),
                    )
                }
            },
            // An audience goes back only while the address, on this run's
            // environment, still holds exactly what the run set: a later
            // change, or the address moving elsewhere, is never reverted.
            RunResource::AddressAudience {
                hostname,
                before,
                after,
            } if !checked => match ops.address_audience(hostname).await {
                Ok(Some(current)) if current == *after => {}
                // An earlier undo put it back already, or it is not here
                // any more: nothing to restore.
                Ok(Some(current)) if current == *before => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(None) => {
                    entry.state = JournalState::Absent;
                    entry.at = now;
                    continue;
                }
                Ok(Some(current)) => return stop(results, pause(entry, current.describe(), now)),
                Err(error) => {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Temps could not read who {hostname} is for to check it still \
                             holds what this run set, so it touched nothing from there on: \
                             {error} Undo again to retry."
                        )),
                    )
                }
            },
            // A tunnel is checked for what else it serves, then marked
            // `deleting`, and that journaled, before any provider call:
            // sync then never brings it back, and an interrupted undo
            // finishes the removal instead of reverting it.
            RunResource::Connector { id, name } if !entry.deleting => {
                if !checked {
                    match ops.tunnel_hostnames(*id).await {
                        Ok(hosts) => {
                            let extra: Vec<String> = hosts
                                .into_iter()
                                .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
                                .filter(|h| {
                                    !journaled.contains(h)
                                        || matches!(not_ours.get(h), Some(Some(_)))
                                })
                                .collect();
                            if !extra.is_empty() {
                                return stop(results, pause(entry, extra.join(", "), now));
                            }
                        }
                        Err(error) => {
                            return stop_at(
                                results,
                                &resource,
                                Stop::Failed(format!(
                                    "Temps could not tell what tunnel {name} publishes now, so \
                                     it left the tunnel and everything this run did before it: \
                                     {error} Undo again to retry."
                                )),
                            )
                        }
                    }
                }
                match ops.mark_tunnel_deleting(*id, name).await {
                    Ok(tunnel_id) => {
                        entry.deleting = true;
                        entry.tunnel_id = tunnel_id;
                        entry.at = now;
                    }
                    Err(error) => {
                        return stop_at(
                            results,
                            &resource,
                            Stop::Failed(format!(
                                "Temps could not start removing tunnel {name}, so it left it and \
                                 everything this run did before it: {error} Undo again to retry."
                            )),
                        )
                    }
                }
                if let Err(error) = sink.save_journal(journal).await {
                    return stop_at(
                        results,
                        &resource,
                        Stop::Failed(format!(
                            "Tunnel {name} is marked for removal, but Temps could not record \
                             that: {error} It finishes removing the tunnel in the background; \
                             undo again to carry on with the rest."
                        )),
                    );
                }
            }
            _ => {}
        }
        let entry = &mut journal[index];
        // Set when undo leaves the resource in place on purpose.
        let mut kept: Option<String> = None;
        // Set when it was gone already.
        let mut gone = false;
        let outcome = match (&provider, &resource) {
            (Some(provider), resource) => provider.remove(resource).await,
            (None, resource) => match resource {
                // Kept before this (`stays_connected`).
                RunResource::DnsProvider { .. }
                | RunResource::ManagedDomain { .. }
                | RunResource::AutoManageEnabled { .. } => Ok(()),
                RunResource::Connector { id, .. } => {
                    ops.delete_tunnel(*id, entry.tunnel_id.as_deref()).await
                }
                RunResource::CustomDomain { domain, .. } if kept_addresses.contains_key(domain) => {
                    kept = kept_addresses.get(domain).cloned();
                    Ok(())
                }
                RunResource::CustomDomain { id, domain } => {
                    match ops.detach_domain(*id, domain).await {
                        Ok(DomainDetach::Detached) => Ok(()),
                        Ok(DomainDetach::Gone) => {
                            gone = true;
                            Ok(())
                        }
                        Ok(DomainDetach::Moved) => {
                            kept = Some(ADDRESS_MOVED.to_string());
                            Ok(())
                        }
                        Ok(DomainDetach::Renamed) => {
                            kept = Some(ADDRESS_RENAMED.to_string());
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                RunResource::HostnameChoice {
                    hostname, previous, ..
                } => ops.restore_hostname_choice(hostname, *previous).await,
                RunResource::DnsRecord {
                    hostname,
                    label,
                    record_type,
                    ..
                } => ops.remove_dns_record(hostname, label, record_type).await,
                RunResource::DnsChange {
                    hostname,
                    record_type,
                    before,
                    ..
                } => ops
                    .write_dns_record(
                        hostname,
                        record_type,
                        &before.content,
                        before.run_id,
                        // Put back exactly what was there, its proxy flag
                        // included; one read before this was kept was DNS
                        // only, as every run wrote then.
                        Some(before.proxied.unwrap_or(false)),
                    )
                    .await
                    .map(|_| ())
                    .map_err(|e| e.message),
                RunResource::AddressAudience {
                    hostname,
                    before,
                    after,
                } => match restored_binding(ops, hostname, before, after).await {
                    Ok(Binding::AsBefore) => {
                        let held = (!checked).then_some(after);
                        ops.set_address_audience(hostname, before, held).await
                    }
                    // Who it admits goes back; the worker it is bound to
                    // stays the one that still serves it.
                    Ok(Binding::Current(why)) => {
                        let target = AddressAudience {
                            private_node_id: after.private_node_id,
                            private_listener: after.private_listener.clone(),
                            private_via: after.private_via.clone(),
                            private_service: after.private_service.clone(),
                            ..before.clone()
                        };
                        let written = ops
                            .set_address_audience(hostname, &target, (!checked).then_some(after))
                            .await;
                        if written.is_ok() {
                            kept = Some(why);
                        }
                        written
                    }
                    Ok(Binding::SignInGone) => {
                        kept = Some(ACCESS_APP_GONE.to_string());
                        Ok(())
                    }
                    Err(error) => {
                        return stop_at(
                            results,
                            resource,
                            Stop::Failed(format!(
                                "Temps could not tell whether {hostname} would still answer the \
                                 way it did before this run, so it left who it is for as it is, \
                                 and everything this run did before it: {error} Undo again to \
                                 retry."
                            )),
                        )
                    }
                    Ok(Binding::Nowhere(why)) => {
                        return stop_at(
                            results,
                            resource,
                            Stop::Failed(format!(
                                "Temps left who {hostname} is for and the worker it is bound to \
                                 as they are, and everything this run did before it: {why} \
                                 Undo again once a worker serves it."
                            )),
                        )
                    }
                },
                RunResource::HttpPolicy {
                    hostname,
                    before,
                    after,
                } => {
                    let held = (!checked).then_some(Some(*after));
                    ops.set_http_policy(hostname, *before, held).await
                }
                RunResource::Certificate { domain, domain_id } => {
                    match ops
                        .delete_certificate(
                            domain,
                            *domain_id,
                            &of_run(&address_key(domain), &detached),
                        )
                        .await
                    {
                        Ok(CertificateUndo::Removed) => Ok(()),
                        Ok(CertificateUndo::Kept(why)) => {
                            kept = Some(why);
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                }
                // Only a provider removes its own resources.
                RunResource::TailscaleServe { .. }
                | RunResource::TailscaleService { .. }
                | RunResource::TailscaleCredential { .. } => Ok(()),
                RunResource::EnvironmentHosts { connector_id, .. } => {
                    ops.set_environment_hosts(*connector_id, false).await
                }
                // Only a provider removes its own resources.
                RunResource::EdgeRule { .. } | RunResource::AccessApp { .. } => Ok(()),
            },
        };
        let label = match &resource {
            RunResource::EnvironmentHosts { name, .. } => {
                format!("Withdrew the environment addresses from tunnel {name}")
            }
            RunResource::HostnameChoice {
                hostname,
                previous: PreviousChoice::Off,
                ..
            } => format!("Took {hostname} off tunnels again"),
            RunResource::HostnameChoice {
                hostname,
                previous: PreviousChoice::Tunnel { .. },
                ..
            } => format!("Put {hostname} back on the tunnel chosen before"),
            RunResource::DnsChange {
                hostname, before, ..
            } => format!("Put {hostname} back to {}", before.describe()),
            RunResource::AddressAudience {
                hostname, before, ..
            } => format!("Made {hostname} {} again", before.describe()),
            RunResource::HttpPolicy {
                hostname, before, ..
            } => format!("Put {hostname} back to {}", policy_text(*before)),
            other => format!("Removed {}", other.describe()),
        };
        if kept.is_some() {
            entry.state = JournalState::Kept;
            entry.at = now;
        } else if outcome.is_ok() {
            entry.state = JournalState::Absent;
            entry.at = now;
        } else {
            entry.state = JournalState::Done;
            entry.resource = Some(resource.clone());
        }
        let failed_tunnel = match (&resource, &outcome) {
            (RunResource::Connector { name, .. }, Err(error)) => Some(format!(
                "Tunnel {name} is being removed but is not gone yet: {error} Temps keeps \
                 removing it in the background and never brings it back; undo again to carry \
                 on with what this run did before it."
            )),
            _ => None,
        };
        // The choices that go with an address are settled with it.
        let waiting = match &resource {
            RunResource::CustomDomain { domain, .. } => {
                let settled = match (&kept, &outcome) {
                    (Some(why), _) => AddressSettled::Kept(why.clone()),
                    (None, Ok(())) => AddressSettled::Removed,
                    (None, Err(error)) => AddressSettled::Failed(error.clone()),
                };
                detached.insert(domain.clone(), settled.clone());
                with_address
                    .remove(domain)
                    .map(|waiting| (domain.clone(), settled, waiting))
            }
            _ => None,
        };
        results.push(match (kept, &resource) {
            (Some(why), RunResource::Certificate { domain, .. }) => UndoResult::kept(
                resource.clone(),
                format!("Kept the certificate record for {domain}"),
                why,
            ),
            (Some(why), RunResource::AddressAudience { hostname, .. })
                if why == ACCESS_APP_GONE =>
            {
                UndoResult::kept(
                    resource.clone(),
                    format!("Left who {hostname} is for as it is"),
                    why,
                )
            }
            (
                Some(why),
                RunResource::AddressAudience {
                    hostname, before, ..
                },
            ) => UndoResult::kept(
                resource.clone(),
                format!(
                    "Kept {hostname} on the worker that serves it, and made it {} again",
                    before.describe()
                ),
                why,
            ),
            (Some(why), _) => UndoResult::kept(
                resource.clone(),
                format!("Kept {}", resource.describe()),
                why,
            ),
            (None, _) if gone => UndoResult::done(
                resource.clone(),
                format!("{} was removed already", resource.describe()),
            ),
            (None, _) => UndoResult::of(resource.clone(), label, outcome.clone()),
        });
        if let Some((domain, settled, waiting)) = waiting {
            for (at, resource, label) in waiting {
                results.push(with_detached_address(
                    &mut journal[at],
                    resource,
                    label,
                    &domain,
                    &settled,
                    now,
                ));
            }
        }
        if let Some(why) = failed_tunnel {
            // Its DNS provider, older, is what removing it needs.
            return stop(results, Stop::Failed(why));
        }
    }
    UndoOutcome {
        results,
        stopped: None,
    }
}

/// A choice that goes with an address this run attached, settled as the
/// address was: removed with it, kept with it (for the same reason), or not
/// undone, still to retry, when the address could not be detached.
fn with_detached_address(
    entry: &mut JournalEntry,
    resource: RunResource,
    label: String,
    hostname: &str,
    settled: &AddressSettled,
    now: temps_core::DBDateTime,
) -> UndoResult {
    match settled {
        AddressSettled::Removed => {
            entry.state = JournalState::Absent;
            entry.at = now;
            UndoResult::done(resource, label)
        }
        AddressSettled::Kept(why) => {
            entry.state = JournalState::Kept;
            entry.at = now;
            UndoResult::kept(
                resource.clone(),
                format!("Kept {} with {hostname}", resource.describe()),
                why.clone(),
            )
        }
        AddressSettled::Failed(error) => UndoResult::failed(
            resource,
            label,
            format!("{hostname} could not be detached, so this stays with it: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::tailscale;
    use crate::providers::tailscale::run::{still_ours, TailscaleOps};
    use crate::reachability::model::{label_says_kept, AddressSource, Audience};
    use crate::reachability::token_check::{
        PermissionCheck, PermissionState, TokenCheckResult, TokenPermission,
    };
    use temps_entities::tailnet_serve_entries::{REPORT_APPLIED, REPORT_CONFLICT};

    /// The id the fake gives the certificate record a run creates.
    const FAKE_CERTIFICATE_ROW: i32 = 70;

    /// Why the fake's undo keeps a certificate record without an id.
    const LEGACY_CERTIFICATE_KEPT: &str = "it was recorded before Temps kept record ids";

    /// [`super::decide`] with the providers every test run has.
    fn decide(
        journal: &mut [JournalEntry],
        key: &str,
        decision: Decision,
        undoing: bool,
    ) -> Result<(), String> {
        super::decide(
            journal,
            key,
            decision,
            undoing,
            &Fake::default().providers(),
        )
    }

    fn done(intent: Intent, resource: RunResource) -> JournalEntry {
        JournalEntry {
            state: JournalState::Done,
            resource: Some(resource),
            ..JournalEntry::pending(intent.key(0), intent, chrono::Utc::now())
        }
    }

    /// Journals nowhere, remembering what it was given.
    #[derive(Default)]
    struct Journaled(Mutex<Vec<Vec<JournalEntry>>>);

    #[async_trait]
    impl JournalSink for Journaled {
        async fn save_journal(&self, journal: &[JournalEntry]) -> Result<(), String> {
            self.0.lock().expect("lock").push(journal.to_vec());
            Ok(())
        }
    }

    fn record(content: &str, run_id: Option<i32>, modified: &str) -> DnsRecordState {
        DnsRecordState {
            provider_id: 3,
            label: "myapp".into(),
            record_id: Some("rec-1".into()),
            record_type: "A".into(),
            content: content.into(),
            modified_on: Some(modified.into()),
            managed: true,
            run_id,
            proxied: Some(false),
            proxy_toggled_run_id: None,
        }
    }
    use std::sync::Mutex;

    use crate::providers::cloudflare::edge_rules::{same_rule, EdgeRuleError, EdgeRuleSeen};
    use crate::providers::cloudflare::run::{EdgeRuleAt, EdgeRuleMade};
    use crate::reachability::edge_rules::EdgeRulePurpose;

    /// Records every call; fails the ones named in `fail`.
    #[derive(Default)]
    struct Fake {
        calls: Mutex<Vec<String>>,
        fail: Vec<&'static str>,
        zone: Option<ZoneState>,
        existing_domain: Option<(i32, i32)>,
        choice: Option<Option<i32>>,
        /// The choice `route_hostname` was told to expect, once called.
        route_expected: Mutex<Option<Option<Option<i32>>>>,
        published_after: usize,
        reachable: bool,
        resolves: bool,
        /// What the certificate step finds.
        certificate: CertificateState,
        polls: Mutex<usize>,
        /// What `find` answers, by intent key without the run prefix.
        found: Mutex<Vec<(String, RunResource)>>,
        /// The one DNS record there is.
        dns: Mutex<Option<DnsRecordState>>,
        audience: Mutex<Option<AddressAudience>>,
        /// What the tunnel publishes now.
        served: Mutex<Vec<String>>,
        /// The Access applications in Cloudflare.
        access_apps: Mutex<Vec<AccessApp>>,
        /// What claiming a Serve entry finds; `None` creates entry 70.
        serve_claim: Option<ServeClaim>,
        /// The Serve entry and its worker's last report.
        serve_status: Mutex<Option<ServeEntryStatus>>,
        /// What releasing this run's reference leaves; `None` is
        /// `Removing`.
        serve_release: Option<ServeRelease>,
        /// This run's reference to the entry.
        serve_ref: Mutex<Option<(i32, bool)>>,
        /// The Service in the tailnet now.
        service: Mutex<Option<ServiceDefinition>>,
        /// The devices advertising it.
        service_hosts: Mutex<Vec<ServiceHost>>,
        /// The Serve entries naming it.
        service_entries: Mutex<Vec<ServiceEntryHost>>,
        /// The workers whose active Serve entry serves the address.
        serving: Mutex<Vec<String>>,
        /// What `service_creation` answers.
        creation: Option<(ServiceDefinition, temps_core::DBDateTime)>,
        /// What a confirmed delete finds; `None` deletes.
        deletion: Option<ServiceDeletion>,
        /// Reads of the Service so far, and after how many it is gone.
        service_reads: Mutex<usize>,
        vanish_after: Option<usize>,
        /// Whether the tunnel publishes every environment's host.
        environment_hosts: Mutex<bool>,
        /// The zone's Cloudflare rules (ADR 070), by purpose.
        edge_rules: Mutex<Vec<(EdgeRulePurpose, EdgeRuleSeen)>>,
        /// How adding a rule fails, by purpose.
        edge_refusals: Vec<(EdgeRulePurpose, EdgeRuleError)>,
        /// The address's recorded HTTPS-only choice (ADR 070 D1).
        http_policy: Mutex<Option<HttpPolicy>>,
        /// Why releasing the saved OAuth client keeps it; `None` removes it.
        credential_kept: Option<String>,
        /// Workers with no active Serve entry for the address.
        not_serving: Vec<i32>,
        /// The Service the workers serve the address at, if it is one's.
        serving_service: Option<String>,
        /// An address signs people in through the run's Access app.
        access_app_in_use: bool,
        /// Another setup uses the run's Serve entry too.
        serve_shared: bool,
        /// The address left the run's environment, bound to its worker still.
        serves_moved: bool,
        /// What detaching an address finds; `None` detaches it.
        detach: Option<DomainDetach>,
        /// Why the address is no longer the run's.
        not_ours: Option<NotOurs>,
        /// What the next questions about it answer, before `not_ours`.
        next_not_ours: Mutex<Vec<Option<NotOurs>>>,
    }

    impl Fake {
        fn log(&self, call: impl Into<String>) {
            self.calls.lock().expect("lock").push(call.into());
        }
        fn result(&self, name: &'static str) -> Result<(), String> {
            self.log(name);
            if self.fail.contains(&name) {
                Err(format!("{name} broke"))
            } else {
                Ok(())
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().expect("lock").clone()
        }
        fn exists(&self, intent: &Intent, resource: RunResource) {
            self.found
                .lock()
                .expect("lock")
                .push((intent.key(0), resource));
        }
    }

    #[async_trait]
    impl RunOps for Fake {
        async fn find(&self, _run_id: i32, intent: &Intent) -> Result<Option<RunResource>, String> {
            self.log(format!("find {}", intent.key(0)));
            if self.fail.contains(&"find") {
                return Err("database is down".into());
            }
            let key = intent.key(0);
            Ok(self
                .found
                .lock()
                .expect("lock")
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, r)| r.clone()))
        }
        async fn save_dns_provider(
            &self,
            _run_id: i32,
            name: &str,
            _zone: &str,
            _token: &str,
        ) -> Result<i32, String> {
            self.result("save_dns_provider")?;
            assert_eq!(name, "Cloudflare example.com");
            Ok(30)
        }
        async fn managed_zone(&self, _p: i32, _z: &str) -> Result<Option<ZoneState>, String> {
            self.log("managed_zone");
            Ok(self.zone)
        }
        async fn add_managed_zone(&self, _p: i32, _z: &str) -> Result<(), String> {
            self.result("add_managed_zone")
        }
        async fn set_auto_manage(&self, _p: i32, _z: &str, on: bool) -> Result<(), String> {
            self.log(format!("set_auto_manage {on}"));
            Ok(())
        }
        async fn verify_zone(&self, _p: i32, _z: &str) -> Result<bool, String> {
            self.log("verify_zone");
            Ok(!self.fail.contains(&"verify_zone"))
        }
        async fn tunnel_status(&self, _id: i32) -> Result<TunnelStatus, String> {
            self.log("tunnel_status");
            Ok(TunnelStatus {
                status: "ready".into(),
                last_error: None,
                replicas: vec![(2, "ready".into(), Some(4), None)],
            })
        }
        async fn mark_tunnel_deleting(
            &self,
            id: i32,
            _name: &str,
        ) -> Result<Option<String>, String> {
            self.log(format!("mark_tunnel_deleting {id}"));
            Ok(Some(format!("cf-{id}")))
        }
        async fn tunnel_hostnames(&self, id: i32) -> Result<Vec<String>, String> {
            self.log(format!("tunnel_hostnames {id}"));
            Ok(self.served.lock().expect("lock").clone())
        }
        async fn delete_tunnel(&self, id: i32, tunnel_id: Option<&str>) -> Result<(), String> {
            if let Some(tunnel_id) = tunnel_id {
                self.log(format!("tunnel_id {tunnel_id}"));
            }
            self.log(format!("delete_tunnel {id}"));
            if self.fail.contains(&"delete_tunnel") {
                return Err("Cloudflare is down".into());
            }
            Ok(())
        }
        async fn find_custom_domain(&self, _host: &str) -> Result<Option<(i32, i32)>, String> {
            self.log("find_custom_domain");
            Ok(self.existing_domain)
        }
        async fn attach_domain(
            &self,
            _p: i32,
            _e: i32,
            _host: &str,
            initial: Option<&AddressAudience>,
        ) -> Result<i32, String> {
            if let Some(initial) = initial {
                self.log(format!("attach_domain as {}", initial.describe()));
            }
            self.result("attach_domain")?;
            if let Some(initial) = initial {
                *self.audience.lock().expect("lock") = Some(initial.clone());
            }
            Ok(50)
        }
        async fn detach_domain(&self, id: i32, _hostname: &str) -> Result<DomainDetach, String> {
            self.log(format!("detach_domain {id}"));
            if self.fail.contains(&"detach_domain") {
                return Err("database is down".into());
            }
            Ok(self.detach.unwrap_or(DomainDetach::Detached))
        }
        async fn address_not_ours(
            &self,
            host: &str,
            _of_run: &RunAddress,
        ) -> Result<Option<NotOurs>, String> {
            let mut answers = self.next_not_ours.lock().expect("lock");
            if !answers.is_empty() {
                self.log(format!("address_not_ours {host}"));
                return Ok(answers.remove(0));
            }
            if self.fail.contains(&"address_not_ours") {
                return Err("database is down".into());
            }
            Ok(self.not_ours)
        }
        async fn hostname_choice(&self, _host: &str) -> Result<Option<Option<i32>>, String> {
            self.log("hostname_choice");
            Ok(self.choice)
        }
        async fn route_hostname(
            &self,
            _host: &str,
            connector_id: i32,
            expected: Option<Option<i32>>,
        ) -> Result<(), String> {
            self.log(format!("route_hostname {connector_id}"));
            *self.route_expected.lock().unwrap() = Some(expected);
            Ok(())
        }
        async fn restore_hostname_choice(
            &self,
            host: &str,
            previous: PreviousChoice,
        ) -> Result<(), String> {
            self.log(format!("restore_hostname_choice {host} {previous:?}"));
            Ok(())
        }
        async fn hostname_state(&self, _host: &str) -> Result<(String, String), String> {
            let mut polls = self.polls.lock().expect("lock");
            *polls += 1;
            self.log("hostname_state");
            Ok(if *polls > self.published_after {
                (
                    "published".into(),
                    "Published through tunnel 'example-com'.".into(),
                )
            } else {
                ("pending".into(), "Being published.".into())
            })
        }
        async fn read_dns_record(
            &self,
            _host: &str,
            _record_type: &str,
        ) -> Result<Option<DnsRecordState>, String> {
            self.log("read_dns_record");
            if self.fail.contains(&"read_dns_record") {
                return Err("Cloudflare timed out".into());
            }
            Ok(self.dns.lock().expect("lock").clone())
        }
        async fn write_dns_record(
            &self,
            _host: &str,
            _record_type: &str,
            content: &str,
            run_id: Option<i32>,
            proxied: Option<bool>,
        ) -> Result<String, WriteError> {
            self.log(format!("write_dns_record {content} {run_id:?}"));
            self.log(format!("dns_record_proxied {proxied:?}"));
            if self.fail.contains(&"write_dns_record") {
                return Err(WriteError::unknown("the request timed out"));
            }
            if self.fail.contains(&"write_refused") {
                return Err(WriteError::refused("set_dns_record broke"));
            }
            *self.dns.lock().expect("lock") = Some(DnsRecordState {
                proxied: Some(proxied.unwrap_or(false)),
                ..record(content, run_id, "written")
            });
            Ok("myapp".into())
        }
        async fn reclaim_dns_record(
            &self,
            host: &str,
            record_type: &str,
            run_id: i32,
        ) -> Result<(), String> {
            self.log(format!("reclaim_dns_record {host} {record_type} {run_id}"));
            if self.fail.contains(&"reclaim_dns_record") {
                return Err("Cloudflare timed out".into());
            }
            let mut dns = self.dns.lock().expect("lock");
            if let Some(record) = dns.as_mut() {
                record.managed = true;
                record.run_id = Some(run_id);
                record.proxy_toggled_run_id = None;
            }
            Ok(())
        }
        async fn remove_dns_record(
            &self,
            host: &str,
            label: &str,
            record_type: &str,
        ) -> Result<(), String> {
            self.log(format!("remove_dns_record {host} {label} {record_type}"));
            Ok(())
        }
        async fn certificate_state(
            &self,
            _host: &str,
            listener: Listener,
        ) -> Result<CertificateState, String> {
            self.log(format!("certificate_state {listener:?}"));
            Ok(self.certificate)
        }
        async fn start_certificate(&self, _host: &str, challenge: &str) -> Result<i32, String> {
            self.log(format!("challenge {challenge}"));
            self.result("start_certificate")
                .map(|()| FAKE_CERTIFICATE_ROW)
        }
        async fn finish_certificate(
            &self,
            _host: &str,
            _email: &str,
            challenge: &str,
        ) -> Result<(), String> {
            self.log(format!("issue over {challenge}"));
            self.result("finish_certificate")
        }
        async fn delete_certificate(
            &self,
            host: &str,
            domain_id: Option<i32>,
            _of_run: &RunAddress,
        ) -> Result<CertificateUndo, String> {
            self.log(format!("delete_certificate {host} {domain_id:?}"));
            // As the live undo: without the row's id, it is kept.
            Ok(match domain_id {
                Some(_) => CertificateUndo::Removed,
                None => CertificateUndo::Kept(LEGACY_CERTIFICATE_KEPT.into()),
            })
        }
        async fn resolve(&self, _host: &str) -> Vec<IpAddr> {
            self.log("resolve");
            if self.resolves {
                vec!["203.0.113.5".parse().expect("ip")]
            } else {
                Vec::new()
            }
        }
        async fn reachability(&self, host: &str) -> AddressReachability {
            self.log("reachability");
            AddressReachability {
                address: host.into(),
                audience: Audience::Public,
                source: AddressSource::CustomDomain,
                custom_domain_id: None,
                way_in: None,
                state: if self.reachable {
                    ReachState::Reachable
                } else {
                    ReachState::NotReachable
                },
                reason: "checked".into(),
                action: None,
                network: None,
                nothing_set_up: false,
                private_dns: None,
                internal: None,
                extent: None,
                lost_internet_at: None,
                findings: Vec::new(),
            }
        }
        async fn address_audience(&self, _host: &str) -> Result<Option<AddressAudience>, String> {
            Ok(self.audience.lock().expect("lock").clone())
        }
        async fn set_address_audience(
            &self,
            _host: &str,
            audience: &AddressAudience,
            held: Option<&AddressAudience>,
        ) -> Result<(), String> {
            let mut current = self.audience.lock().expect("lock");
            if held.is_some_and(|held| *held != current.clone().unwrap_or_default()) {
                return Err("just changed".into());
            }
            self.log(format!("set_address_audience {}", audience.describe()));
            *current = Some(audience.clone());
            Ok(())
        }
        async fn http_policy(&self, _host: &str) -> Result<Option<Option<HttpPolicy>>, String> {
            Ok(Some(*self.http_policy.lock().expect("lock")))
        }
        async fn set_http_policy(
            &self,
            _host: &str,
            policy: Option<HttpPolicy>,
            held: Option<Option<HttpPolicy>>,
        ) -> Result<(), String> {
            let mut current = self.http_policy.lock().expect("lock");
            if held.is_some_and(|held| held != *current) {
                return Err("just changed".into());
            }
            self.log(format!(
                "set_http_policy {}",
                policy.map_or("none", HttpPolicy::as_str)
            ));
            *current = policy;
            Ok(())
        }
        async fn environment_hosts(&self, connector_id: i32) -> Result<bool, String> {
            self.log(format!("environment_hosts {connector_id}"));
            Ok(*self.environment_hosts.lock().expect("lock"))
        }
        async fn set_environment_hosts(&self, connector_id: i32, on: bool) -> Result<(), String> {
            self.result("set_environment_hosts")?;
            self.log(format!("set_environment_hosts {connector_id} {on}"));
            *self.environment_hosts.lock().expect("lock") = on;
            Ok(())
        }
        async fn sleep(&self, _duration: Duration) {}

        fn providers(&self) -> Vec<Box<dyn ProviderRun + '_>> {
            vec![
                Box::new(crate::providers::cloudflare::run::CloudflareRun::new(self)),
                Box::new(crate::providers::tailscale::run::TailscaleRun::new(self)),
            ]
        }
    }

    #[async_trait]
    impl TailscaleOps for Fake {
        async fn find_credential(
            &self,
            run_id: i32,
            name: &str,
        ) -> Result<Option<RunResource>, String> {
            self.find(
                run_id,
                &Intent::TailscaleCredential {
                    name: name.to_string(),
                },
            )
            .await
        }
        async fn claim_serve_entry(
            &self,
            _run_id: i32,
            wish: &ServeWish,
        ) -> Result<ServeClaim, String> {
            self.log(format!(
                "claim_serve_entry {} {} {}",
                wish.target.node_name, wish.address_id, wish.hostname
            ));
            if self.fail.contains(&"claim_serve_entry") {
                return Err("database is down".into());
            }
            let claim = self
                .serve_claim
                .clone()
                .unwrap_or(ServeClaim::Created { entry_id: 70 });
            match &claim {
                ServeClaim::Created { entry_id } => {
                    *self.serve_ref.lock().expect("lock") = Some((*entry_id, true))
                }
                ServeClaim::Found { entry_id } => {
                    *self.serve_ref.lock().expect("lock") = Some((*entry_id, false))
                }
                ServeClaim::Differs(_) | ServeClaim::Removing => {}
            }
            Ok(claim)
        }
        async fn serve_reference(
            &self,
            _run_id: i32,
            _node_id: i32,
            address_id: &str,
        ) -> Result<Option<(i32, bool)>, String> {
            self.log(format!("serve_reference {address_id}"));
            Ok(*self.serve_ref.lock().expect("lock"))
        }
        async fn serve_entry(
            &self,
            _node_id: i32,
            _address_id: &str,
        ) -> Result<Option<ServeEntryStatus>, String> {
            self.log("serve_entry");
            Ok(self.serve_status.lock().expect("lock").clone())
        }
        async fn release_serve_entry(
            &self,
            _run_id: i32,
            _node_id: i32,
            address_id: &str,
            _changed_at: temps_core::DBDateTime,
        ) -> Result<ServeRelease, String> {
            self.log(format!("release_serve_entry {address_id}"));
            *self.serve_ref.lock().expect("lock") = None;
            let release = self.serve_release.clone().unwrap_or(ServeRelease::Removing);
            if release == ServeRelease::Removing {
                if let Some(status) = self.serve_status.lock().expect("lock").as_mut() {
                    status.removing = true;
                }
            }
            Ok(release)
        }
        async fn forget_serve_entry(&self, entry_id: i32) -> Result<(), String> {
            self.log(format!("forget_serve_entry {entry_id}"));
            Ok(())
        }
        async fn save_tailscale_credential(
            &self,
            _run_id: i32,
            name: &str,
            _credential: &TailscaleCredential,
        ) -> Result<i32, String> {
            self.log(format!("save_tailscale_credential {name}"));
            if self.fail.contains(&"save_tailscale_credential") {
                return Err("the OAuth client lacks the `services` scope".into());
            }
            Ok(31)
        }
        async fn release_tailscale_credential(&self, id: i32) -> Result<Option<String>, String> {
            self.log(format!("release_tailscale_credential {id}"));
            Ok(self.credential_kept.clone())
        }
        async fn read_service(&self, name: &str) -> Result<Option<ServiceDefinition>, String> {
            self.log(format!("read_service {name}"));
            if self.fail.contains(&"read_service") {
                return Err("403 Forbidden".into());
            }
            let mut reads = self.service_reads.lock().expect("lock");
            *reads += 1;
            if self.vanish_after.is_some_and(|after| *reads > after) {
                return Ok(None);
            }
            Ok(self.service.lock().expect("lock").clone())
        }
        async fn create_service(&self, definition: &ServiceDefinition) -> Result<(), WriteError> {
            self.log(format!("create_service {}", definition.comment));
            if self.fail.contains(&"create_service") {
                return Err(WriteError {
                    message: "500 from Tailscale".into(),
                    maybe_applied: false,
                });
            }
            *self.service.lock().expect("lock") = Some(ServiceDefinition {
                addrs: vec!["100.100.1.5".into()],
                ..definition.clone()
            });
            Ok(())
        }
        async fn service_hosts(&self, name: &str) -> Result<Vec<ServiceHost>, String> {
            self.log(format!("service_hosts {name}"));
            Ok(self.service_hosts.lock().expect("lock").clone())
        }
        async fn service_entries(&self, name: &str) -> Result<Vec<ServiceEntryHost>, String> {
            self.log(format!("service_entries {name}"));
            if self.fail.contains(&"service_entries") {
                return Err("database is down".into());
            }
            Ok(self.service_entries.lock().expect("lock").clone())
        }
        async fn only_serve_reference(
            &self,
            _run_id: i32,
            node_id: i32,
            address_id: &str,
        ) -> Result<bool, String> {
            self.log(format!("only_serve_reference {node_id} {address_id}"));
            Ok(!self.serve_shared)
        }
        async fn address_on(
            &self,
            node_id: i32,
            address_id: &str,
            hostname: &str,
        ) -> Result<bool, String> {
            self.log(format!("address_on {node_id} {address_id} {hostname}"));
            Ok(self.serves_moved)
        }
        async fn serving_entry(
            &self,
            node_id: i32,
            hostname: &str,
        ) -> Result<Option<ServingEntry>, String> {
            self.log(format!("serving_entry {node_id} {hostname}"));
            if self.fail.contains(&"serving_entry") {
                return Err("serving_entry broke".into());
            }
            Ok(
                (!self.not_serving.contains(&node_id)).then(|| ServingEntry {
                    address_id: "custom:50".into(),
                    service: self.serving_service.clone(),
                }),
            )
        }
        async fn nodes_serving(
            &self,
            _run_id: i32,
            hostname: &str,
            _changed_at: temps_core::DBDateTime,
            _address_ids: &[String],
        ) -> Result<Vec<String>, String> {
            self.log(format!("nodes_serving {hostname}"));
            Ok(self.serving.lock().expect("lock").clone())
        }
        async fn service_creation(
            &self,
            name: &str,
            creator_run_id: i32,
        ) -> Result<Option<(ServiceDefinition, temps_core::DBDateTime)>, String> {
            self.log(format!("service_creation {name} {creator_run_id}"));
            Ok(self.creation.clone())
        }
        async fn delete_service(
            &self,
            tailnet: &str,
            name: &str,
            _creator_run_id: i32,
            shown: &ServiceDefinition,
        ) -> Result<ServiceDeletion, String> {
            self.log(format!("delete_service {tailnet} {name} {}", shown.comment));
            Ok(self.deletion.clone().unwrap_or(ServiceDeletion::Deleted))
        }
    }

    #[async_trait]
    impl crate::providers::cloudflare::run::CloudflareOps for Fake {
        async fn create_edge_rule(
            &self,
            run_id: i32,
            connector_id: Option<i32>,
            host: &str,
            purpose: EdgeRulePurpose,
        ) -> Result<EdgeRuleMade, EdgeRuleError> {
            self.log(format!(
                "create_edge_rule {host} {purpose:?} via {connector_id:?}"
            ));
            if let Some((_, error)) = self.edge_refusals.iter().find(|(p, _)| *p == purpose) {
                return Err(error.clone());
            }
            let mut rules = self.edge_rules.lock().expect("lock");
            if let Some((_, rule)) = rules
                .iter()
                .find(|(p, r)| *p == purpose && same_rule(r, purpose, host))
            {
                return Ok(EdgeRuleMade::AlreadyThere(
                    rule.description.clone().unwrap_or_default(),
                ));
            }
            let reference =
                crate::providers::cloudflare::edge_rules::rule_ref("abcd", run_id, purpose);
            // The rule as Cloudflare would return it: Temps' body, with an id.
            let mut body =
                crate::providers::cloudflare::edge_rules::rule_body(purpose, host, &reference);
            body["id"] = serde_json::json!(format!("rule-{}", rules.len() + 1));
            let rule = crate::providers::cloudflare::edge_rules::parse_rule(&body).expect("rule");
            rules.push((purpose, rule.clone()));
            Ok(EdgeRuleMade::Created(Box::new(RunResource::EdgeRule {
                hostname: host.to_string(),
                purpose,
                provider_id: 30,
                zone: "example.com".into(),
                zone_id: "zone-1".into(),
                ruleset_id: format!("rs-{}", purpose.phase()),
                rule_id: rule.id,
                expression: rule.expression,
            })))
        }
        async fn find_edge_rule(
            &self,
            _run_id: i32,
            connector_id: Option<i32>,
            host: &str,
            purpose: EdgeRulePurpose,
        ) -> Result<Option<RunResource>, String> {
            self.find(
                0,
                &Intent::EdgeRule {
                    hostname: host.to_string(),
                    purpose,
                    connector_id,
                },
            )
            .await
        }
        async fn edge_rule(&self, rule: &EdgeRuleAt) -> Result<Option<EdgeRuleSeen>, String> {
            self.result("edge_rule")?;
            Ok(self
                .edge_rules
                .lock()
                .expect("lock")
                .iter()
                .find(|(_, r)| r.id == rule.rule_id)
                .map(|(_, r)| r.clone()))
        }
        async fn delete_edge_rule(&self, rule: &EdgeRuleAt) -> Result<(), String> {
            self.log(format!("delete_edge_rule {}", rule.rule_id));
            self.edge_rules
                .lock()
                .expect("lock")
                .retain(|(_, r)| r.id != rule.rule_id);
            Ok(())
        }

        async fn find_access_app(
            &self,
            provider_id: i32,
            name: &str,
            host: &str,
        ) -> Result<Option<RunResource>, String> {
            self.find(
                0,
                &Intent::AccessApp {
                    provider_id,
                    name: name.to_string(),
                    hostname: host.to_string(),
                },
            )
            .await
        }
        async fn access_app(
            &self,
            _provider_id: i32,
            id: &str,
        ) -> Result<Option<AccessApp>, String> {
            self.result("access_app")?;
            Ok(self
                .access_apps
                .lock()
                .expect("lock")
                .iter()
                .find(|a| a.id == id)
                .cloned())
        }
        async fn create_access_app(
            &self,
            provider_id: i32,
            name: &str,
            host: &str,
            policy: &AccessPolicyAnswer,
        ) -> Result<AccessApp, WriteError> {
            self.log(format!(
                "create_access_app {provider_id} {name} {host} {}",
                policy.emails.join(",")
            ));
            if self.fail.contains(&"create_access_app") {
                return Err(WriteError::refused("Cloudflare refused it"));
            }
            let app = access_app_named("app-1", name, host, "policy-v1");
            self.access_apps.lock().expect("lock").push(app.clone());
            Ok(app)
        }
        async fn delete_access_app(&self, provider_id: i32, id: &str) -> Result<(), String> {
            self.log(format!("delete_access_app {provider_id} {id}"));
            self.access_apps
                .lock()
                .expect("lock")
                .retain(|a| a.id != id);
            Ok(())
        }
        async fn access_app_signs_in(
            &self,
            access: &AccessBinding,
            host: &str,
        ) -> Result<bool, String> {
            self.result("access_app_signs_in")?;
            let apps = self.access_apps.lock().expect("lock").clone();
            Ok(super::super::access::signs_in(apps, access, host).unwrap_or(false))
        }
        async fn access_app_in_use(&self, _provider_id: i32, _id: &str) -> Result<bool, String> {
            self.result("access_app_in_use")?;
            Ok(self.access_app_in_use)
        }
        async fn check_token(&self, _token: &str, _zone: &str) -> TokenCheckResult {
            self.log("check_token");
            let state = if self.fail.contains(&"check_token") {
                PermissionState::Missing
            } else {
                PermissionState::Present
            };
            TokenCheckResult {
                valid: true,
                error: None,
                zones: vec!["example.com".into()],
                checked_zone: Some("example.com".into()),
                permissions: vec![PermissionCheck {
                    permission: TokenPermission::DnsEdit,
                    label: "Zone · DNS · Edit".into(),
                    state,
                    detail: String::new(),
                }],
                scope: None,
                ready: state == PermissionState::Present,
                template_url: String::new(),
            }
        }
        async fn create_tunnel(
            &self,
            _run_id: i32,
            _name: &str,
            _provider_id: i32,
            _domain: &str,
            _node_ids: &[i32],
        ) -> Result<(i32, TunnelStatus), (Option<i32>, String)> {
            self.log("create_tunnel");
            if self.fail.contains(&"create_tunnel") {
                return Err((Some(40), "Cloudflare refused it".into()));
            }
            Ok((
                40,
                TunnelStatus {
                    status: "ready".into(),
                    last_error: None,
                    replicas: Vec::new(),
                },
            ))
        }
    }

    fn access_app_named(id: &str, name: &str, host: &str, policies: &str) -> AccessApp {
        AccessApp {
            id: id.into(),
            name: name.into(),
            app_type: super::super::access::SELF_HOSTED.into(),
            domain: host.into(),
            aud: format!("aud-{id}"),
            domains: vec![host.into()],
            policies: policies.into(),
        }
    }

    fn access_input(existing: Option<AccessApp>) -> RunInput {
        RunInput {
            option: PlanOptionKind::ExistingTunnel,
            steps: steps(&[
                StepKind::AccessApp,
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            audience: Some((
                AddressAudience::signed_in(temps_core::gate::GateKind::CloudflareAccess, None),
                AddressAudience::public(),
            )),
            access: Some(AccessRun {
                provider_id: 7,
                existing,
                name: "temps-myapp.example.com-abcd".into(),
                policy: AccessPolicyAnswer {
                    emails: vec!["ana@example.com".into()],
                    email_domains: vec![],
                },
            }),
            ..token_input()
        }
    }

    /// An address the run makes signed-in is attached with its gate, bound
    /// to its Access app, in the same write: no route table ever has it
    /// open. Setting the audience afterwards then has nothing to change.
    #[tokio::test]
    async fn a_signed_in_address_is_attached_already_gated() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(&access_input(None), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let calls = ops.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("attach_domain as ")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("set_address_audience")),
            "{calls:?}"
        );
        let audience = ops
            .audience
            .lock()
            .expect("lock")
            .clone()
            .expect("attached");
        assert_eq!(
            audience.gate_access.map(|binding| binding.app_id),
            Some("app-1".to_string())
        );

        // A public address is attached as before.
        let plain = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(&token_input(), &plain, &Saved::default(), timing()).await;
        assert!(
            !plain
                .calls()
                .iter()
                .any(|c| c.starts_with("attach_domain as ")),
            "{:?} {:?}",
            record.state,
            plain.calls()
        );
    }

    /// A private run attaches its address private in the insert itself: a
    /// run that stops right after inserting it (before its journal records
    /// the row) never leaves a public route behind. A tailnet run attaches
    /// it with nobody on its list, then writes who it admits.
    #[tokio::test]
    async fn a_private_run_attaches_its_address_already_private() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let input = private_input(16);
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let calls = ops.calls();
        let (planned, _) = input.audience.clone().expect("audience");
        let attach = calls
            .iter()
            .position(|c| c.starts_with("attach_domain"))
            .expect("attached");
        assert_eq!(
            calls[attach],
            format!("attach_domain as {}", planned.describe()),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.starts_with("set_address_audience")),
            "{calls:?}"
        );

        let mut tailnet = private_input(17);
        let principal =
            temps_core::tailnet::TailnetPrincipal::parse("ana@example.com").expect("principal");
        if let Some((after, _)) = tailnet.audience.as_mut() {
            after.audience = Audience::TailnetUsers;
            after.principals = vec![principal.clone()];
        }
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(&tailnet, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let calls = ops.calls();
        let attach = calls
            .iter()
            .find(|c| c.starts_with("attach_domain"))
            .expect("attached");
        let mut admitting_nobody = tailnet.audience.clone().expect("audience").0;
        admitting_nobody.principals.clear();
        assert_eq!(
            *attach,
            format!("attach_domain as {}", admitting_nobody.describe()),
            "{calls:?}"
        );
        let audience = ops.audience.lock().expect("lock").clone().expect("set");
        assert_eq!(audience.principals, vec![principal]);
    }

    /// ADR 065 D9: the app is created and journaled before the address is
    /// attached, and the address records it, so the listener checks that
    /// app's AUD.
    #[tokio::test]
    async fn an_access_run_creates_the_app_first_and_binds_the_address_to_it() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(&access_input(None), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let calls = ops.calls();
        let created_at = calls
            .iter()
            .position(|c| c.starts_with("create_access_app 7 temps-myapp.example.com-abcd"))
            .expect("created");
        let attached_at = calls
            .iter()
            .position(|c| c.starts_with("attach_domain"))
            .expect("attached");
        assert!(created_at < attached_at, "{calls:?}");
        assert_eq!(
            record.created()[0],
            RunResource::AccessApp {
                provider_id: 7,
                id: "app-1".into(),
                name: "temps-myapp.example.com-abcd-r0".into(),
                hostname: "myapp.example.com".into(),
                aud: "aud-app-1".into(),
                policies: "policy-v1".into(),
            }
        );
        let audience = ops.audience.lock().expect("lock").clone().expect("set");
        assert_eq!(
            audience.gate_access,
            Some(AccessBinding {
                provider_id: 7,
                app_id: "app-1".into(),
                aud: "aud-app-1".into(),
            })
        );
    }

    #[tokio::test]
    async fn an_existing_access_app_is_used_as_found_and_never_journaled_or_deleted() {
        let existing = access_app_named("theirs", "team app", "myapp.example.com", "p");
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        ops.access_apps.lock().expect("lock").push(existing.clone());
        let record = execute(
            &access_input(Some(existing)),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("create_access_app")));
        assert!(record
            .journal
            .iter()
            .all(|e| !matches!(e.intent, Intent::AccessApp { .. })));
        let audience = ops.audience.lock().expect("lock").clone().expect("set");
        assert_eq!(
            audience.gate_access.map(|b| b.app_id),
            Some("theirs".to_string())
        );

        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_access_app")));
    }

    #[tokio::test]
    async fn an_existing_access_app_deleted_since_planning_fails_the_run() {
        let existing = access_app_named("theirs", "team app", "myapp.example.com", "p");
        let ops = Fake::default();
        let record = execute(
            &access_input(Some(existing)),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Failed);
        assert!(record
            .error
            .expect("error")
            .contains("deleted in Cloudflare"));
        assert!(!ops.calls().iter().any(|c| c.starts_with("attach_domain")));
    }

    #[tokio::test]
    async fn an_access_address_is_never_set_without_its_app() {
        let input = RunInput {
            steps: steps(&[StepKind::SetAudience]),
            access: None,
            ..access_input(None)
        };
        let ops = Fake::default();
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed);
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("set_address_audience")));
    }

    /// A create that timed out is found again by name and domain, so each
    /// run names its app for itself: an app another run made for the same
    /// address is never journaled as this run's, nor deleted by its undo.
    #[tokio::test]
    async fn each_run_names_its_access_app_for_itself() {
        let mut names = Vec::new();
        for run_id in [41, 42] {
            let ops = Fake {
                reachable: true,
                ..Default::default()
            };
            let input = RunInput {
                run_id,
                ..access_input(None)
            };
            let record = execute(&input, &ops, &Saved::default(), timing()).await;
            assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
            let Some(Intent::AccessApp { name, .. }) = record
                .journal
                .iter()
                .map(|e| e.intent.clone())
                .find(|i| matches!(i, Intent::AccessApp { .. }))
            else {
                panic!("journaled");
            };
            let created = format!("create_access_app 7 {name} myapp.example.com");
            assert!(
                ops.calls().iter().any(|c| c.starts_with(&created)),
                "{:?}",
                ops.calls()
            );
            names.push(name);
        }
        assert_eq!(
            names,
            vec![
                "temps-myapp.example.com-abcd-r41".to_string(),
                "temps-myapp.example.com-abcd-r42".to_string()
            ]
        );
    }

    #[tokio::test]
    async fn a_refused_access_app_is_journaled_absent_not_pending() {
        let ops = Fake {
            fail: vec!["create_access_app"],
            ..Default::default()
        };
        let record = execute(&access_input(None), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed);
        let entry = record
            .journal
            .iter()
            .find(|e| matches!(e.intent, Intent::AccessApp { .. }))
            .expect("journaled before the call");
        assert_eq!(entry.state, JournalState::Absent);
        assert!(!ops.calls().iter().any(|c| c.starts_with("attach_domain")));
    }

    fn access_journal() -> Vec<JournalEntry> {
        vec![done(
            Intent::AccessApp {
                provider_id: 7,
                name: "temps-myapp.example.com-abcd".into(),
                hostname: "myapp.example.com".into(),
            },
            RunResource::AccessApp {
                provider_id: 7,
                id: "app-1".into(),
                name: "temps-myapp.example.com-abcd".into(),
                hostname: "myapp.example.com".into(),
                aud: "aud-app-1".into(),
                policies: "policy-v1".into(),
            },
        )]
    }

    #[tokio::test]
    async fn undo_deletes_the_access_app_it_created_while_unchanged() {
        let ops = Fake::default();
        ops.access_apps.lock().expect("lock").push(access_app_named(
            "app-1",
            "temps-myapp.example.com-abcd",
            "myapp.example.com",
            "policy-v1",
        ));
        let mut journal = access_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(ops
            .calls()
            .contains(&"delete_access_app 7 app-1".to_string()));
        assert_eq!(journal[0].state, JournalState::Absent);
    }

    /// The address behind the app [`access_journal`]'s run created.
    fn behind_app_1() -> AddressAudience {
        AddressAudience {
            gate_access: Some(AccessBinding {
                provider_id: 7,
                app_id: "app-1".into(),
                aud: "aud-app-1".into(),
            }),
            ..AddressAudience::signed_in(temps_core::gate::GateKind::CloudflareAccess, None)
        }
    }

    fn made(before: AddressAudience, after: AddressAudience) -> JournalEntry {
        done(
            Intent::AddressAudience {
                hostname: "myapp.example.com".into(),
                before: before.clone(),
                after: after.clone(),
            },
            RunResource::AddressAudience {
                hostname: "myapp.example.com".into(),
                before,
                after,
            },
        )
    }

    fn app_1(host: &str) -> AccessApp {
        access_app_named("app-1", "temps-myapp.example.com-abcd", host, "policy-v1")
    }

    /// Run A put a public address behind an Access app it created; run B made
    /// it public again. Undone newest first, B's undo restores the sign-in and
    /// A's takes it and the app away. Undone oldest first, A's deletes the
    /// app, so B's leaves the address public and says why, instead of
    /// restoring a sign-in nobody could pass. Both end where they started.
    #[tokio::test]
    async fn undo_in_any_order_never_restores_a_sign_in_whose_access_app_is_gone() {
        let public = AddressAudience::public;
        for oldest_first in [false, true] {
            let mut a = access_journal();
            a.push(made(public(), behind_app_1()));
            let mut b = vec![made(behind_app_1(), public())];
            let ops = Fake::default();
            ops.access_apps
                .lock()
                .expect("lock")
                .push(app_1("myapp.example.com"));
            *ops.audience.lock().expect("lock") = Some(public());
            let now = || ops.audience.lock().expect("lock").clone();
            let apps = || ops.access_apps.lock().expect("lock").len();

            if oldest_first {
                let first = undo(&mut a, &ops, 1, &Journaled::default()).await;
                assert_eq!(first.stopped, None, "{first:?}");
                assert_eq!(apps(), 0);
                let second = undo(&mut b, &ops, 2, &Journaled::default()).await;
                assert_eq!(second.stopped, None, "{second:?}");
                assert_eq!(second.results.len(), 1, "{second:?}");
                assert_eq!(second.results[0].kept.as_deref(), Some(ACCESS_APP_GONE));
                assert!(
                    second.results[0]
                        .label
                        .starts_with("Left who myapp.example.com is for"),
                    "{second:?}"
                );
                assert_eq!(b[0].state, JournalState::Kept);
            } else {
                let first = undo(&mut b, &ops, 2, &Journaled::default()).await;
                assert_eq!(first.stopped, None, "{first:?}");
                assert_eq!(first.results[0].kept, None, "{first:?}");
                assert_eq!(now(), Some(behind_app_1()));
                let second = undo(&mut a, &ops, 1, &Journaled::default()).await;
                assert_eq!(second.stopped, None, "{second:?}");
                assert_eq!(apps(), 0);
            }
            assert_eq!(now(), Some(public()), "oldest first: {oldest_first}");
        }
    }

    /// An app that no longer covers the address, or issues other tokens than
    /// the address asks for, signs nobody in either, even when the user said
    /// to restore. When Temps cannot tell, undo stops without a change.
    #[tokio::test]
    async fn undo_restores_a_sign_in_only_through_an_app_that_still_signs_people_in() {
        let other_tokens = AccessApp {
            aud: "aud-other".into(),
            ..app_1("myapp.example.com")
        };
        for app in [app_1("other.example.com"), other_tokens] {
            for decision in [None, Some(Decision::Overwrite)] {
                let ops = Fake::default();
                ops.access_apps.lock().expect("lock").push(app.clone());
                *ops.audience.lock().expect("lock") = Some(AddressAudience::public());
                let mut journal = vec![made(behind_app_1(), AddressAudience::public())];
                journal[0].undo_decision = decision;
                let outcome = undo(&mut journal, &ops, 2, &Journaled::default()).await;
                assert_eq!(outcome.stopped, None, "{outcome:?}");
                assert_eq!(outcome.results[0].kept.as_deref(), Some(ACCESS_APP_GONE));
                assert_eq!(
                    *ops.audience.lock().expect("lock"),
                    Some(AddressAudience::public())
                );
            }
        }

        let ops = Fake {
            fail: vec!["access_app_signs_in"],
            ..Default::default()
        };
        *ops.audience.lock().expect("lock") = Some(AddressAudience::public());
        let mut journal = vec![made(behind_app_1(), AddressAudience::public())];
        let outcome = undo(&mut journal, &ops, 2, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("Undo again to retry")),
            "{outcome:?}"
        );
        assert_eq!(
            *ops.audience.lock().expect("lock"),
            Some(AddressAudience::public())
        );
        assert_eq!(journal[0].state, JournalState::Done);
    }

    /// A signed-in address the run made private to a worker: with its Access
    /// app gone undo leaves it on that worker, so the Serve entry it answers
    /// through stays too. With the app still there both go back.
    #[tokio::test]
    async fn undo_keeps_the_serve_entry_of_an_address_whose_sign_in_is_gone() {
        let host = "myapp.example.com";
        let private = AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(2),
            private_via: Some("tailscale_serve".into()),
            ..AddressAudience::default()
        };
        for app_there in [true, false] {
            let ops = Fake {
                serve_release: Some(ServeRelease::Gone),
                ..Default::default()
            };
            if app_there {
                ops.access_apps.lock().expect("lock").push(app_1(host));
            }
            *ops.audience.lock().expect("lock") = Some(private.clone());
            let mut journal = vec![
                made(behind_app_1(), private.clone()),
                served_on_worker_2(host),
            ];
            let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
            let released = ops
                .calls()
                .iter()
                .any(|c| c.starts_with("release_serve_entry"));
            assert_eq!(released, app_there, "{outcome:?}");
            let now = ops.audience.lock().expect("lock").clone();
            if app_there {
                assert_eq!(outcome.stopped, None, "{outcome:?}");
                assert_eq!(now, Some(behind_app_1()));
            } else {
                assert!(
                    matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("it would answer nowhere")),
                    "{outcome:?}"
                );
                assert_eq!(now, Some(private.clone()));
            }
        }
    }

    /// An address that moved to another environment still signs people in
    /// through the app: without it nobody could, so undo leaves it and says
    /// so, even one the user said to delete. When Temps cannot tell, undo
    /// stops there.
    #[tokio::test]
    async fn undo_never_deletes_an_access_app_an_address_still_uses() {
        let ops = |in_use: bool, fail: Vec<&'static str>| {
            let ops = Fake {
                access_app_in_use: in_use,
                fail,
                ..Default::default()
            };
            ops.access_apps.lock().expect("lock").push(access_app_named(
                "app-1",
                "temps-myapp.example.com-abcd",
                "myapp.example.com",
                "policy-v1",
            ));
            ops
        };
        let deleted = |ops: &Fake| {
            ops.calls()
                .iter()
                .any(|c| c.starts_with("delete_access_app"))
        };
        for decision in [None, Some(Decision::Overwrite)] {
            let ops = ops(true, vec![]);
            let mut journal = access_journal();
            journal[0].undo_decision = decision;
            let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
            assert!(outcome.stopped.is_none(), "{outcome:?}");
            assert!(!deleted(&ops));
            assert!(
                outcome.results[0]
                    .kept
                    .as_deref()
                    .is_some_and(|why| why.contains("still signs people in through it")),
                "{outcome:?}"
            );
        }

        let ops = ops(false, vec!["access_app_in_use"]);
        let mut journal = access_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("Undo again to retry")),
            "{outcome:?}"
        );
        assert!(!deleted(&ops));
        assert_eq!(journal[0].state, JournalState::Done);
    }

    #[tokio::test]
    async fn undo_pauses_on_an_access_app_whose_policies_were_edited() {
        let ops = Fake::default();
        ops.access_apps.lock().expect("lock").push(access_app_named(
            "app-1",
            "temps-myapp.example.com-abcd",
            "myapp.example.com",
            "policy-edited",
        ));
        let mut journal = access_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Conflict(why)) if why.contains("was edited in Cloudflare")),
            "{outcome:?}"
        );
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_access_app")));
        assert_eq!(journal[0].state, JournalState::Conflict);

        // Keep: undo leaves it.
        let mut kept = journal.clone();
        decide(&mut kept, &journal[0].key, Decision::Keep, true).expect("decide");
        let outcome = undo(&mut kept, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_access_app")));

        // Delete it anyway.
        decide(&mut journal, &kept[0].key, Decision::Overwrite, true).expect("decide");
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(ops
            .calls()
            .contains(&"delete_access_app 7 app-1".to_string()));
    }

    #[tokio::test]
    async fn undo_leaves_an_access_app_moved_to_another_domain_or_already_gone() {
        let ops = Fake::default();
        ops.access_apps.lock().expect("lock").push(access_app_named(
            "app-1",
            "temps-myapp.example.com-abcd",
            "other.example.com",
            "policy-v1",
        ));
        let mut journal = access_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(outcome.results[0].label.starts_with("Left Access app"));
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_access_app")));

        let ops = Fake::default();
        let mut journal = access_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_access_app")));
        assert_eq!(journal[0].state, JournalState::Absent);
    }

    #[derive(Default)]
    struct Saved(Mutex<Vec<RunRecord>>, bool);

    #[async_trait]
    impl RunSink for Saved {
        async fn save(&self, record: &RunRecord) -> Result<(), String> {
            if self.1 {
                return Err("disk full".into());
            }
            self.0.lock().expect("lock").push(record.clone());
            Ok(())
        }
    }

    fn timing() -> Timing {
        Timing {
            poll: Duration::from_millis(1),
            connect: Duration::from_millis(5),
            publish: Duration::from_millis(5),
            dns: Duration::from_millis(5),
        }
    }

    fn steps(kinds: &[StepKind]) -> Vec<PlanStep> {
        kinds
            .iter()
            .map(|kind| PlanStep {
                kind: *kind,
                label: format!("{kind:?}"),
            })
            .collect()
    }

    fn token_input() -> RunInput {
        RunInput {
            run_id: 0,
            route_confirmed: false,
            planned_choice: None,
            existing_address_id: None,
            project_id: 1,
            environment_id: 7,
            environment_name: "production".into(),
            option: PlanOptionKind::NewTunnelWithToken,
            address: "myapp.example.com".into(),
            steps: steps(&[
                StepKind::CheckToken,
                StepKind::SaveDnsProvider,
                StepKind::ManageDomain,
                StepKind::CreateTunnel,
                StepKind::WaitForTunnel,
                StepKind::AttachDomain,
                StepKind::RouteHostname,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            tunnel: None,
            new_tunnel: Some(NewTunnel {
                provider_id: None,
                provider_name: "Cloudflare example.com".into(),
                zone: "example.com".into(),
                domain: "example.com".into(),
                name: "example-com".into(),
                worker: NamedId {
                    id: 2,
                    name: "master".into(),
                },
            }),
            token: Some("secret-token".into()),
            direct: None,
            direct_on_worker: Some(false),
            acme_email: None,
            dns_before: PlannedRecord::Absent,
            certificate_challenge: None,
            dns_proxied: None,
            audience: None,
            access: None,
            serve: None,
            tailscale_service: None,
            tailscale_credential: None,
            http_policy: None,
            planned_http_policy: None,
        }
    }

    #[tokio::test]
    async fn a_token_run_records_everything_it_creates_in_order() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let sink = Saved::default();
        let record = execute(&token_input(), &ops, &sink, timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            record.live_url.as_deref(),
            Some("https://myapp.example.com")
        );
        assert_eq!(
            record.created(),
            vec![
                RunResource::DnsProvider {
                    id: 30,
                    name: "Cloudflare example.com".into()
                },
                RunResource::ManagedDomain {
                    provider_id: 30,
                    domain: "example.com".into()
                },
                RunResource::Connector {
                    id: 40,
                    name: "example-com".into()
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into()
                },
                RunResource::HostnameChoice {
                    hostname: "myapp.example.com".into(),
                    connector_id: 40,
                    previous: PreviousChoice::Automatic,
                },
            ]
        );
        assert!(record.steps.iter().all(|s| s.status == RunStepStatus::Done));
        // Progress was saved as it happened, and the token never was.
        let saved = sink.0.lock().expect("lock");
        assert!(saved.len() > record.steps.len());
        assert!(!format!("{saved:?}").contains("secret-token"));
    }

    #[tokio::test]
    async fn a_failed_step_undoes_the_run_newest_first() {
        let ops = Fake {
            fail: vec!["attach_domain"],
            ..Default::default()
        };
        let record = execute(&token_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed);
        let error = record.error.expect("error");
        assert!(error.starts_with("attach_domain broke"), "{error}");
        assert!(error.contains("was removed"));
        let undo_calls: Vec<String> = ops
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("delete_") || c.starts_with("remove_"))
            .collect();
        assert_eq!(
            undo_calls,
            vec!["delete_tunnel 40"],
            "the account and its zone are not undone"
        );
        assert!(record.undo.iter().all(|u| u.ok));
        let attach = record
            .steps
            .iter()
            .find(|s| s.kind == StepKind::AttachDomain)
            .expect("step");
        assert_eq!(attach.status, RunStepStatus::Failed);
    }

    #[tokio::test]
    async fn undo_leaves_alone_what_the_run_found_already_there() {
        // The zone was managed with automatic DNS off; the domain was already
        // on this environment and already chosen for the tunnel.
        let ops = Fake {
            zone: Some(ZoneState {
                auto_manage: false,
                verified: true,
            }),
            existing_domain: Some((51, 7)),
            choice: Some(Some(40)),
            reachable: true,
            ..Default::default()
        };
        let mut input = token_input();
        input.new_tunnel = Some(NewTunnel {
            provider_id: Some(3),
            ..input.new_tunnel.clone().expect("tunnel")
        });
        input.token = None;
        input.option = PlanOptionKind::NewTunnel;
        input
            .steps
            .retain(|s| !matches!(s.kind, StepKind::CheckToken | StepKind::SaveDnsProvider));
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            record.created(),
            vec![
                RunResource::AutoManageEnabled {
                    provider_id: 3,
                    domain: "example.com".into()
                },
                RunResource::Connector {
                    id: 40,
                    name: "example-com".into()
                },
            ]
        );
        let mut journal = record.journal.clone();
        let results = undo(&mut journal, &ops, 0, &Journaled::default())
            .await
            .results;
        assert_eq!(
            results.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            vec![
                "Removed Tunnel example-com",
                "Kept Automatic DNS for example.com"
            ]
        );
        assert!(!ops.calls().contains(&"set_auto_manage false".to_string()));
        assert!(!ops.calls().iter().any(|c| c.starts_with("detach_domain")));
    }

    #[tokio::test]
    async fn an_undo_failure_is_reported_and_the_rest_still_removed() {
        let ops = Fake {
            fail: vec!["detach_domain"],
            ..Default::default()
        };
        let mut journal = vec![
            done(
                Intent::DnsProvider { name: "cf".into() },
                RunResource::DnsProvider {
                    id: 30,
                    name: "cf".into(),
                },
            ),
            done(
                Intent::CustomDomain {
                    domain: "myapp.example.com".into(),
                    environment_id: 7,
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into(),
                },
            ),
        ];
        let results = undo(&mut journal, &ops, 0, &Journaled::default())
            .await
            .results;
        assert!(!results[0].ok);
        assert_eq!(results[0].error.as_deref(), Some("database is down"));
        assert!(results[1].ok);
    }

    /// A tunnel that could not be removed stops undo: its DNS provider,
    /// older, is what removing it needs. It stays `deleting`.
    #[tokio::test]
    async fn a_tunnel_that_could_not_be_removed_keeps_what_it_needs() {
        let ops = Fake {
            fail: vec!["delete_tunnel"],
            ..Default::default()
        };
        let mut journal = vec![
            done(
                Intent::DnsProvider { name: "cf".into() },
                RunResource::DnsProvider {
                    id: 30,
                    name: "cf".into(),
                },
            ),
            done(
                Intent::Connector { name: "t".into() },
                RunResource::Connector {
                    id: 40,
                    name: "t".into(),
                },
            ),
        ];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.results.len(), 1);
        assert!(!outcome.results[0].ok);
        assert!(
            matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("never brings it back"))
        );
        assert_eq!(journal[0].state, JournalState::Done, "not settled yet");
        assert!(journal[1].deleting);
        assert_eq!(journal[1].state, JournalState::Done);

        // Undo again: it is not marked twice, and finishes.
        let ops = Fake::default();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("mark_tunnel_deleting")));
        assert_eq!(
            ops.calls()
                .into_iter()
                .filter(|c| c.starts_with("delete_"))
                .collect::<Vec<_>>(),
            vec!["delete_tunnel 40"]
        );
    }

    /// ADR 064 D4: the tunnel is marked `deleting`, and that journaled,
    /// before the provider tunnel is touched.
    #[tokio::test]
    async fn undo_marks_a_tunnel_deleting_and_journals_it_before_removing_it() {
        let ops = Fake::default();
        let mut journal = vec![done(
            Intent::Connector { name: "t".into() },
            RunResource::Connector {
                id: 40,
                name: "t".into(),
            },
        )];
        let sink = Journaled::default();
        let outcome = undo(&mut journal, &ops, 0, &sink).await;
        assert!(outcome.stopped.is_none());
        let calls = ops.calls();
        let mark = calls
            .iter()
            .position(|c| c == "mark_tunnel_deleting 40")
            .expect("marked");
        let delete = calls
            .iter()
            .position(|c| c == "delete_tunnel 40")
            .expect("deleted");
        assert!(mark < delete);
        // The provider tunnel id read when marking is what is deleted.
        assert!(calls.contains(&"tunnel_id cf-40".to_string()));
        let saved = sink.0.lock().expect("lock");
        assert!(saved[0][0].deleting, "journaled as deleting first");
        assert_eq!(saved[0][0].state, JournalState::Done);
        assert_eq!(journal[0].state, JournalState::Absent);
    }

    fn tunnel_journal() -> Vec<JournalEntry> {
        vec![
            done(
                Intent::DnsProvider { name: "cf".into() },
                RunResource::DnsProvider {
                    id: 30,
                    name: "cf".into(),
                },
            ),
            done(
                Intent::Connector { name: "t".into() },
                RunResource::Connector {
                    id: 40,
                    name: "t".into(),
                },
            ),
            done(
                Intent::HostnameChoice {
                    hostname: "myapp.example.com".into(),
                    connector_id: 40,
                    previous: PreviousChoice::Automatic,
                },
                RunResource::HostnameChoice {
                    hostname: "myapp.example.com".into(),
                    connector_id: 40,
                    previous: PreviousChoice::Automatic,
                },
            ),
        ]
    }

    /// ADR 064 D4 (fourth amendment): sync published another hostname on
    /// the run's tunnel through auto-publish. Undo pauses naming it, and
    /// touches neither the tunnel nor what it runs on until the user says.
    #[tokio::test]
    async fn a_tunnel_serving_a_hostname_the_run_never_journaled_pauses_undo() {
        let ops = Fake::default();
        *ops.served.lock().expect("lock") =
            vec!["myapp.example.com".into(), "Other.Example.com.".into()];
        let mut journal = tunnel_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        let Some(Stop::Conflict(why)) = &outcome.stopped else {
            panic!("expected a conflict, got {:?}", outcome.stopped);
        };
        assert!(
            why.contains("Tunnel t now also publishes other.example.com"),
            "{why}"
        );
        // The run's own hostname choice, newer, was put back.
        assert_eq!(outcome.results.len(), 1);
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("mark_tunnel_deleting") || c.starts_with("delete_")));
        assert_eq!(journal[1].state, JournalState::Conflict);

        // Keep: the tunnel stays, and so does the DNS provider it uses.
        let mut kept = journal.clone();
        let key = journal[1].key.clone();
        decide(&mut kept, &key, Decision::Keep, true).expect("decided");
        let outcome = undo(&mut kept, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops.calls().iter().any(|c| c.starts_with("delete_")));
        assert!(
            outcome.results[0]
                .label
                .starts_with("Kept Cloudflare account cf")
                || outcome.results[0].label.starts_with("Kept"),
            "{:?}",
            outcome.results
        );
        assert_eq!(kept[1].undo_decision, Some(Decision::Keep));

        // Remove anyway: journaled, then removed with what it runs on.
        let ops = Fake::default();
        *ops.served.lock().expect("lock") = vec!["other.example.com".into()];
        let key = journal[1].key.clone();
        decide(&mut journal, &key, Decision::Overwrite, true).expect("decided");
        assert_eq!(journal[1].undo_decision, Some(Decision::Overwrite));
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert_eq!(
            ops.calls()
                .into_iter()
                .filter(|c| c.starts_with("delete_"))
                .collect::<Vec<_>>(),
            vec!["delete_tunnel 40"]
        );
    }

    /// A private run interrupted while attaching its address, before it
    /// recorded the row: recovery found nothing it can show it made. The
    /// resume finds a row under the name and stops there instead of taking
    /// it as the address as it was before the run (public), which a rollback
    /// would then put back, opening the private address to everyone.
    #[tokio::test]
    async fn a_resumed_private_run_never_adopts_an_address_its_interrupted_attach_may_have_made() {
        let input = private_input(15);
        let intent = Intent::CustomDomain {
            domain: input.address.clone(),
            environment_id: input.environment_id,
        };
        let mut interrupted = RunRecord::new(&input.steps);
        interrupted.journal = vec![JournalEntry {
            state: JournalState::Absent,
            ..JournalEntry::pending(intent.key(input.run_id), intent, chrono::Utc::now())
        }];
        interrupted.state = RunState::Interrupted;
        let ops = Fake {
            reachable: true,
            existing_domain: Some((50, input.environment_id)),
            ..Default::default()
        };
        let resumed = resume(&input, interrupted, &ops, &Saved::default(), timing()).await;

        assert_eq!(resumed.state, RunState::Failed, "{:?}", resumed.error);
        assert!(
            resumed
                .error
                .as_deref()
                .is_some_and(|e| e.contains("cannot tell whether it is the address this run made")),
            "{:?}",
            resumed.error
        );
        let calls = ops.calls();
        assert!(
            !calls.iter().any(|c| c.starts_with("set_address_audience")
                || c.starts_with("attach_domain")
                || c.starts_with("write_dns_record")),
            "{calls:?}"
        );
        assert!(
            !resumed
                .journal
                .iter()
                .any(|e| matches!(e.intent, Intent::AddressAudience { .. })),
            "no audience is recorded with a made-up earlier state: {:?}",
            resumed.journal
        );
    }

    /// Two runs on one address: the first is interrupted before it opens the
    /// address to everyone in the project, the second then lets in one team
    /// and keeps plain HTTP off. Resuming the first never takes either back.
    #[tokio::test]
    async fn a_resumed_run_never_replaces_a_choice_made_since() {
        use super::super::model::GateAllowList;
        use temps_core::gate::GateKind;
        let everyone = AddressAudience::signed_in(GateKind::Temps, None);
        let one_team = AddressAudience::signed_in(
            GateKind::Temps,
            Some(GateAllowList {
                teams: vec![3],
                ..GateAllowList::default()
            }),
        );
        let input = RunInput {
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::CheckReachability,
            ]),
            audience: Some((everyone.clone(), AddressAudience::public())),
            existing_address_id: Some(50),
            ..token_input()
        };
        let interrupted = |input: &RunInput| {
            let mut record = RunRecord::new(&input.steps);
            record.state = RunState::Interrupted;
            record
        };
        for (now, replaced) in [(AddressAudience::public(), true), (one_team, false)] {
            let ops = Fake {
                existing_domain: Some((50, input.environment_id)),
                audience: Mutex::new(Some(now.clone())),
                reachable: true,
                ..Default::default()
            };
            let resumed = resume(
                &input,
                interrupted(&input),
                &ops,
                &Saved::default(),
                timing(),
            )
            .await;
            let audience = ops.audience.lock().expect("lock").clone();
            if replaced {
                assert_eq!(resumed.state, RunState::Succeeded, "{:?}", resumed.error);
                assert_eq!(audience, Some(everyone.clone()));
                continue;
            }
            assert_eq!(resumed.state, RunState::Failed);
            assert!(
                resumed
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("changed after this run started")),
                "{:?}",
                resumed.error
            );
            assert_eq!(audience, Some(now));
            assert!(resumed.created().is_empty(), "{:?}", resumed.journal);
        }

        let input = RunInput {
            steps: steps(&[StepKind::SetHttpPolicy, StepKind::CheckReachability]),
            http_policy: Some(HttpPolicy::AllowAll),
            planned_http_policy: Some(KeptPolicy { policy: None }),
            ..token_input()
        };
        for (now, kept) in [
            (None, HttpPolicy::AllowAll),
            (Some(HttpPolicy::HttpsOnly), HttpPolicy::HttpsOnly),
        ] {
            let ops = Fake {
                http_policy: Mutex::new(now),
                reachable: true,
                ..Default::default()
            };
            let resumed = resume(
                &input,
                interrupted(&input),
                &ops,
                &Saved::default(),
                timing(),
            )
            .await;
            assert_eq!(resumed.state, RunState::Succeeded, "{:?}", resumed.error);
            assert_eq!(*ops.http_policy.lock().expect("lock"), Some(kept));
        }
        // What the address kept survives being stored with the run.
        let stored = serde_json::to_value(&input).expect("json");
        let read: RunInput = serde_json::from_value(stored).expect("input");
        assert_eq!(read.planned_http_policy, input.planned_http_policy);
    }

    /// A move between workers: `homelab.example.com` was bound to worker 1
    /// and this run bound it to worker 2, after writing a DNS record.
    fn moved_between_workers() -> Vec<JournalEntry> {
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(node),
            private_via: Some("tailscale_serve".into()),
            ..AddressAudience::default()
        };
        vec![
            created_record("203.0.113.5"),
            done(
                Intent::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: on(1),
                    after: on(2),
                },
                RunResource::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: on(1),
                    after: on(2),
                },
            ),
        ]
    }

    /// ADR 065 D4: a worker serves a Service's address only once the
    /// tailnet's admin approved it as the Service's host. Undoing a move
    /// goes back to an approved worker, never to one waiting for approval,
    /// one that is not a host, or one Temps cannot tell about.
    #[tokio::test]
    async fn undo_goes_back_to_a_service_host_only_once_it_is_approved() {
        let entry = |node_id: i32, id: &str| ServiceEntryHost {
            node_id,
            tailscale_node_id: Some(id.into()),
            dns_name: None,
            ..homelab_entry()
        };
        let ops = |hosts: Vec<ServiceHost>, fail: Vec<&'static str>| Fake {
            serving_service: Some("svc:myapp".into()),
            service_entries: Mutex::new(vec![entry(1, "nONE"), entry(2, "nTWO")]),
            service_hosts: Mutex::new(hosts),
            fail,
            ..Default::default()
        };
        let two = || host("nTWO", "two.example.ts.net", Some(false));
        let one = |approved| host("nONE", "one.example.ts.net", approved);
        for (ops, stops_with) in [
            (ops(vec![one(Some(true)), two()], vec![]), None),
            (
                ops(vec![one(Some(false)), two()], vec![]),
                Some("no worker serves"),
            ),
            (
                ops(vec![one(None), two()], vec![]),
                Some("no worker serves"),
            ),
            (ops(vec![two()], vec![]), Some("no worker serves")),
            (
                ops(vec![one(Some(true)), two()], vec!["service_entries"]),
                Some("database is down"),
            ),
        ] {
            let mut journal = moved_between_workers();
            let RunResource::AddressAudience { before, after, .. } =
                journal[1].resource.clone().expect("resource")
            else {
                panic!("an audience");
            };
            *ops.audience.lock().expect("lock") = Some(after.clone());
            *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(9), "written"));
            let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
            let now = ops.audience.lock().expect("lock").clone();
            match stops_with {
                None => {
                    assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
                    assert_eq!(now, Some(before));
                }
                Some(why) => {
                    assert!(
                        matches!(&outcome.stopped, Some(Stop::Failed(e)) if e.contains(why)),
                        "{outcome:?}"
                    );
                    assert_eq!(now, Some(after));
                }
            }
        }
    }

    /// Undo never binds an address to a worker without asking: when no
    /// worker serves it now, or Temps cannot tell, it stops there. Nothing
    /// is written, the entry stays to retry, and nothing older is undone.
    #[tokio::test]
    async fn undo_stops_without_writing_when_no_worker_is_known_to_serve_the_address() {
        let nowhere = Fake {
            not_serving: vec![1, 2],
            ..Default::default()
        };
        let unknown = Fake {
            fail: vec!["serving_entry"],
            ..Default::default()
        };
        for (ops, why) in [
            (nowhere, "no worker serves myapp.example.com now"),
            (unknown, "serving_entry broke"),
        ] {
            let journal = moved_between_workers();
            let RunResource::AddressAudience { after, .. } =
                journal[1].resource.clone().expect("resource")
            else {
                panic!("an audience");
            };
            *ops.audience.lock().expect("lock") = Some(after.clone());
            // Still this run's: undo would remove it if it got there.
            *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(9), "written"));
            let mut journal = journal;
            let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;

            let Some(Stop::Failed(error)) = &outcome.stopped else {
                panic!("expected a failed stop, got {:?}", outcome.stopped);
            };
            assert!(error.contains(why), "{error}");
            assert!(
                outcome
                    .results
                    .iter()
                    .any(|r| !r.ok && matches!(r.resource, RunResource::AddressAudience { .. })),
                "{:?}",
                outcome.results
            );
            let calls = ops.calls();
            assert!(
                !calls
                    .iter()
                    .any(|c| c.starts_with("set_address_audience")
                        || c.starts_with("remove_dns_record")),
                "{calls:?}"
            );
            assert_eq!(ops.audience.lock().expect("lock").as_ref(), Some(&after));
            assert_eq!(journal[1].state, JournalState::Done);
            assert_eq!(journal[0].state, JournalState::Done);
        }
    }

    /// Worker 1's Serve entry is gone (its setup was undone first) and this
    /// run's, on worker 2, is the last one serving the address. Undo stops
    /// before taking it off, whatever else would let it: the address would
    /// answer nowhere and nothing could put the entry back. It goes once
    /// another setup uses the entry or the address, worker 1 serves it, the
    /// address moved on, or it is gone.
    #[tokio::test]
    async fn undo_never_takes_off_the_last_entry_serving_an_address_it_moved() {
        let host = "myapp.example.com";
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(node),
            private_via: Some("tailscale_serve".into()),
            ..AddressAudience::default()
        };
        let journal = || {
            let mut journal = moved_between_workers();
            journal.push(done(
                Intent::TailscaleServe {
                    node_id: 2,
                    node_name: "homelab".into(),
                    address_id: "custom:50".into(),
                    hostname: host.into(),
                    service: None,
                },
                RunResource::TailscaleServe {
                    node_id: 2,
                    node_name: "homelab".into(),
                    address_id: "custom:50".into(),
                    hostname: host.into(),
                    entry_id: 70,
                    created: true,
                },
            ));
            journal
        };
        let released = |ops: &Fake| {
            ops.calls()
                .iter()
                .any(|c| c.starts_with("release_serve_entry"))
        };
        let stranded = |now: Option<AddressAudience>| Fake {
            not_serving: vec![1],
            audience: Mutex::new(now),
            serve_release: Some(ServeRelease::Deleted),
            ..Default::default()
        };

        let ops = stranded(Some(on(2)));
        let mut entries = journal();
        let outcome = undo(&mut entries, &ops, 9, &Journaled::default()).await;
        let Some(Stop::Failed(error)) = &outcome.stopped else {
            panic!("expected a failed stop, got {:?}", outcome.stopped);
        };
        assert!(
            error.contains("myapp.example.com answers through homelab's Serve entry"),
            "{error}"
        );
        assert!(!released(&ops), "{:?}", ops.calls());
        assert!(entries.iter().all(|e| e.state == JournalState::Done));
        assert!(outcome.results.iter().all(|r| !r.ok));

        // A later setup serving it from another worker keeps the address as
        // it is, so bound to worker 2: it still needs this entry.
        let elsewhere = Fake {
            serving: Mutex::new(vec!["nas".into()]),
            not_serving: Vec::new(),
            ..stranded(Some(on(2)))
        };
        let outcome = undo(&mut journal(), &elsewhere, 9, &Journaled::default()).await;
        assert!(matches!(outcome.stopped, Some(Stop::Failed(_))));
        assert!(!released(&elsewhere), "{:?}", elsewhere.calls());

        // Not being able to tell stops there too.
        let unknown = Fake {
            fail: vec!["serving_entry"],
            ..stranded(Some(on(2)))
        };
        let outcome = undo(&mut journal(), &unknown, 9, &Journaled::default()).await;
        assert!(matches!(outcome.stopped, Some(Stop::Failed(_))));
        assert!(!released(&unknown), "{:?}", unknown.calls());

        for (why, ops) in [
            (
                "worker 1 serves it",
                Fake {
                    not_serving: Vec::new(),
                    ..stranded(Some(on(2)))
                },
            ),
            (
                "another setup uses the entry",
                Fake {
                    serve_shared: true,
                    ..stranded(Some(on(2)))
                },
            ),
            ("it moved on", stranded(Some(on(3)))),
            ("it is gone", stranded(None)),
        ] {
            undo(&mut journal(), &ops, 9, &Journaled::default()).await;
            assert!(released(&ops), "{why}: {:?}", ops.calls());
        }
    }

    /// The journal entry of a Serve entry on worker 2, `homelab`.
    fn served_on_worker_2(host: &str) -> JournalEntry {
        done(
            Intent::TailscaleServe {
                node_id: 2,
                node_name: "homelab".into(),
                address_id: "custom:50".into(),
                hostname: host.into(),
                service: None,
            },
            RunResource::TailscaleServe {
                node_id: 2,
                node_name: "homelab".into(),
                address_id: "custom:50".into(),
                hostname: host.into(),
                entry_id: 70,
                created: false,
            },
        )
    }

    /// A second setup of an address already served by the same worker: it
    /// found the address attached, and changed nothing about it or only whom
    /// it admits. Once the first setup is undone this one's reference is the
    /// last, and undoing it leaves the address bound to that worker, so the
    /// entry stays. An address that goes back to public can lose it.
    #[tokio::test]
    async fn undo_never_takes_the_last_entry_off_an_address_that_stays_on_the_worker() {
        let host = "myapp.example.com";
        let on = |ranges: Option<&str>| AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(2),
            private_via: Some("tailscale_serve".into()),
            network_range: ranges.map(str::to_string),
            ..AddressAudience::default()
        };
        let audience = |before: AddressAudience| {
            done(
                Intent::AddressAudience {
                    hostname: host.into(),
                    before: before.clone(),
                    after: on(None),
                },
                RunResource::AddressAudience {
                    hostname: host.into(),
                    before,
                    after: on(None),
                },
            )
        };
        let released = |ops: &Fake| {
            ops.calls()
                .iter()
                .any(|c| c.starts_with("release_serve_entry"))
        };
        for (what, mut journal, stops) in [
            (
                "nothing about the address changed",
                vec![served_on_worker_2(host)],
                true,
            ),
            (
                "only whom it admits changed",
                vec![audience(on(Some("10.0.0.0/8"))), served_on_worker_2(host)],
                true,
            ),
            (
                "it was public before",
                vec![
                    audience(AddressAudience::public()),
                    served_on_worker_2(host),
                ],
                false,
            ),
        ] {
            let ops = Fake {
                audience: Mutex::new(Some(on(None))),
                serve_release: Some(ServeRelease::Deleted),
                ..Default::default()
            };
            let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
            assert_eq!(released(&ops), !stops, "{what}: {:?}", ops.calls());
            if stops {
                assert!(
                    matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("answer nowhere")),
                    "{what}: {:?}",
                    outcome.stopped
                );
                assert!(journal.iter().all(|e| e.state == JournalState::Done));
            } else {
                assert_eq!(outcome.stopped, None, "{what}: {:?}", outcome.results);
            }
        }
    }

    /// Who an address is for changed since the run: where it goes is the
    /// user's to say, so undo asks before the Serve entry goes, not after.
    /// Kept as it is, the address still needs the entry; put back to public,
    /// it does not.
    #[tokio::test]
    async fn undo_asks_who_an_address_is_for_before_its_serve_entry_goes() {
        let host = "myapp.example.com";
        let on = |range: Option<&str>| AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(2),
            private_via: Some("tailscale_serve".into()),
            network_range: range.map(str::to_string),
            ..AddressAudience::default()
        };
        let mut journal = vec![
            done(
                Intent::AddressAudience {
                    hostname: host.into(),
                    before: AddressAudience::public(),
                    after: on(None),
                },
                RunResource::AddressAudience {
                    hostname: host.into(),
                    before: AddressAudience::public(),
                    after: on(None),
                },
            ),
            served_on_worker_2(host),
        ];
        let fake = || Fake {
            audience: Mutex::new(Some(on(Some("10.0.0.0/8")))),
            serve_release: Some(ServeRelease::Deleted),
            ..Default::default()
        };
        let released = |ops: &Fake| {
            ops.calls()
                .iter()
                .any(|c| c.starts_with("release_serve_entry"))
        };
        let ops = fake();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(
            matches!(outcome.stopped, Some(Stop::Conflict(_))),
            "{:?}",
            outcome.stopped
        );
        assert!(!released(&ops), "{:?}", ops.calls());
        assert_eq!(journal[0].state, JournalState::Conflict);
        assert_eq!(journal[1].state, JournalState::Done);
        let key = journal[0].key.clone();

        let mut kept = journal.clone();
        decide(&mut kept, &key, Decision::Keep, true).expect("keep");
        let ops = fake();
        let outcome = undo(&mut kept, &ops, 9, &Journaled::default()).await;
        assert!(matches!(outcome.stopped, Some(Stop::Failed(_))));
        assert!(!released(&ops), "{:?}", ops.calls());

        decide(&mut journal, &key, Decision::Overwrite, true).expect("overwrite");
        let ops = fake();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(released(&ops), "{:?}", ops.calls());
        assert_eq!(
            *ops.audience.lock().expect("lock"),
            Some(AddressAudience::public())
        );
    }

    /// An address moved to another project keeps the worker it is bound to,
    /// so the entry it answers through stays with it, and the rest of the
    /// undo carries on.
    #[tokio::test]
    async fn undo_keeps_the_serve_entry_of_an_address_that_moved_away() {
        let host = "myapp.example.com";
        let mut journal = vec![
            done(
                Intent::CustomDomain {
                    domain: host.into(),
                    environment_id: 7,
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: host.into(),
                },
            ),
            served_on_worker_2(host),
        ];
        let ops = Fake {
            serves_moved: true,
            detach: Some(DomainDetach::Moved),
            ..Default::default()
        };
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(
            !ops.calls()
                .iter()
                .any(|c| c.starts_with("release_serve_entry")),
            "{:?}",
            ops.calls()
        );
        assert_eq!(
            outcome
                .results
                .iter()
                .filter_map(|r| r.kept.as_deref())
                .collect::<Vec<_>>(),
            [SERVES_MOVED_ADDRESS, ADDRESS_MOVED]
        );
        assert!(journal.iter().all(|e| e.state == JournalState::Kept));
    }

    /// An undo whose read of the record failed reports it; the retry finds
    /// the record already gone, which settles it without a result of its
    /// own. The run is undone, and the earlier failure no longer stands.
    #[tokio::test]
    async fn a_retry_that_finds_a_failed_record_gone_leaves_no_failure_standing() {
        use super::super::service::{forget_settled_failures, merge_undo_results, settle_undo};
        let mut journal = vec![created_record("203.0.113.5")];
        let broken = Fake {
            fail: vec!["read_dns_record"],
            ..Default::default()
        };
        let first = undo(&mut journal, &broken, 9, &Journaled::default()).await;
        let settled = settle_undo(RunState::Failed, &first);
        assert!(!settled.undone, "{first:?}");
        let mut all = Vec::new();
        merge_undo_results(&mut all, first.results.iter().cloned());
        forget_settled_failures(&mut all, &journal, settled.undone);
        assert!(all.iter().any(|r| !r.ok), "{all:?}");

        // Removed meanwhile: the retry finds nothing there.
        let retry = undo(&mut journal, &Fake::default(), 9, &Journaled::default()).await;
        assert!(retry.results.is_empty(), "{retry:?}");
        assert_eq!(journal[0].state, JournalState::Absent);
        let settled = settle_undo(RunState::Failed, &retry);
        assert!(settled.undone);
        merge_undo_results(&mut all, retry.results.iter().cloned());
        forget_settled_failures(&mut all, &journal, settled.undone);
        assert!(all.iter().all(|r| r.ok), "{all:?}");
    }

    fn created_record(content: &str) -> JournalEntry {
        done(
            Intent::DnsRecord {
                hostname: "myapp.example.com".into(),
                label: String::new(),
                record_type: "A".into(),
            },
            RunResource::DnsRecord {
                hostname: "myapp.example.com".into(),
                label: "myapp".into(),
                record_type: "A".into(),
                content: Some(content.into()),
            },
        )
    }

    /// ADR 064 D4: undo removes a record it created only while it still
    /// holds what this run wrote, with this run's marker.
    #[tokio::test]
    async fn undo_never_deletes_a_record_without_the_run_marker() {
        // Another run (or a person, through Temps) wrote it since.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(3), "later"));
        let mut journal = vec![created_record("203.0.113.5")];
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(matches!(outcome.stopped, Some(Stop::Conflict(_))));
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("remove_dns_record")));
        // "Remove anyway" is not offered for a record the run did not write.
        let key = journal[0].key.clone();
        assert!(decide(&mut journal, &key, Decision::Overwrite, true).is_err());
        decide(&mut journal, &key, Decision::Keep, true).expect("kept");
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("remove_dns_record")));

        // Not managed by Temps at all: the same.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(DnsRecordState {
            managed: false,
            ..record("203.0.113.5", None, "later")
        });
        let mut journal = vec![created_record("203.0.113.5")];
        assert!(undo(&mut journal, &ops, 9, &Journaled::default())
            .await
            .stopped
            .is_some());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("remove_dns_record")));

        // Still this run's: removed. Gone already: nothing to do.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(9), "written"));
        let mut journal = vec![created_record("203.0.113.5")];
        assert!(undo(&mut journal, &ops, 9, &Journaled::default())
            .await
            .stopped
            .is_none());
        assert!(ops
            .calls()
            .contains(&"remove_dns_record myapp.example.com myapp A".to_string()));
        let ops = Fake::default();
        let mut journal = vec![created_record("203.0.113.5")];
        assert!(undo(&mut journal, &ops, 9, &Journaled::default())
            .await
            .stopped
            .is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("remove_dns_record")));
        assert_eq!(journal[0].state, JournalState::Absent);
    }

    fn direct_input(run_id: i32, dns_before: PlannedRecord) -> RunInput {
        RunInput {
            run_id,
            option: PlanOptionKind::DirectManagedDns,
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetDnsRecord,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
            direct_on_worker: Some(true),
            dns_before,
            ..token_input()
        }
    }

    /// A worker's listener is never sent a wildcard key, so the run asks
    /// whether a certificate covers the address for that listener, and for
    /// the control plane's otherwise.
    #[tokio::test]
    async fn the_certificate_check_names_the_listener_that_ends_tls() {
        for (on_worker, expected) in [
            (true, "certificate_state Worker"),
            (false, "certificate_state ControlPlane"),
        ] {
            let ops = Fake {
                reachable: true,
                ..Default::default()
            };
            let input = RunInput {
                option: PlanOptionKind::DirectManualDns,
                steps: steps(&[StepKind::IssueCertificate]),
                new_tunnel: None,
                token: None,
                direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
                direct_on_worker: Some(on_worker),
                ..token_input()
            };
            execute(&input, &ops, &Saved::default(), timing()).await;
            assert!(
                ops.calls().contains(&expected.to_string()),
                "{:?}",
                ops.calls()
            );
        }
    }

    /// An operator imports a certificate after a run was interrupted while
    /// Let's Encrypt was validating. The resumed run finds it and orders
    /// nothing, for that would replace the import; without one it goes on
    /// with the record it made.
    #[tokio::test]
    async fn a_resumed_run_never_replaces_a_certificate_imported_meanwhile() {
        for (certificate, orders) in [
            (CertificateState::Covered, false),
            (CertificateState::Recorded, true),
        ] {
            let ops = Fake {
                reachable: true,
                certificate,
                ..Default::default()
            };
            let input = RunInput {
                option: PlanOptionKind::DirectManualDns,
                steps: steps(&[StepKind::IssueCertificate]),
                new_tunnel: None,
                token: None,
                direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
                direct_on_worker: Some(true),
                acme_email: Some("ops@example.com".into()),
                ..token_input()
            };
            let domain = "myapp.example.com".to_string();
            let journal = vec![done(
                Intent::Certificate {
                    domain: domain.clone(),
                },
                RunResource::Certificate {
                    domain,
                    domain_id: Some(FAKE_CERTIFICATE_ROW),
                },
            )];
            let mut interrupted = RunRecord::new(&input.steps);
            interrupted.state = RunState::Interrupted;
            interrupted.journal = journal;

            let record = resume(&input, interrupted, &ops, &Saved::default(), timing()).await;

            assert_eq!(record.steps[0].status, RunStepStatus::Done, "{record:?}");
            let calls = ops.calls();
            assert_eq!(
                calls.iter().any(|c| c.starts_with("issue over")),
                orders,
                "{calls:?}"
            );
            assert!(
                !calls.iter().any(|c| c.starts_with("challenge ")),
                "the record was created again: {calls:?}"
            );
        }
    }

    /// A certificate entry journaled before record ids were kept is kept
    /// by undo, a settled outcome: the rest of the run is undone, the entry
    /// says it was kept and why, it no longer counts as created, and a
    /// second undo has nothing left to do.
    #[tokio::test]
    async fn undo_keeps_a_legacy_certificate_entry_and_finishes() {
        let ops = Fake::default();
        let certificate = Intent::Certificate {
            domain: "myapp.example.com".into(),
        };
        let attached = Intent::CustomDomain {
            domain: "myapp.example.com".into(),
            environment_id: 7,
        };
        let mut journal = vec![
            done(
                attached,
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into(),
                },
            ),
            done(
                certificate,
                RunResource::Certificate {
                    domain: "myapp.example.com".into(),
                    domain_id: None,
                },
            ),
        ];

        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None);
        assert!(
            outcome.results.iter().all(|r| r.ok),
            "{:?}",
            outcome.results
        );
        let kept: Vec<&UndoResult> = outcome
            .results
            .iter()
            .filter(|r| r.kept.is_some())
            .collect();
        assert_eq!(kept.len(), 1, "{:?}", outcome.results);
        assert_eq!(
            kept[0].label,
            "Kept the certificate record for myapp.example.com"
        );
        assert_eq!(kept[0].kept.as_deref(), Some(LEGACY_CERTIFICATE_KEPT));
        assert_eq!(journal[0].state, JournalState::Absent);
        assert_eq!(journal[1].state, JournalState::Kept);
        assert!(created(&journal).is_empty(), "{:?}", created(&journal));
        assert!(ops.calls().contains(&"detach_domain 50".to_string()));

        let again = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(again, UndoOutcome::default());
        let deletes = ops
            .calls()
            .iter()
            .filter(|c| c.starts_with("delete_certificate"))
            .count();
        assert_eq!(deletes, 1, "{:?}", ops.calls());
    }

    /// A create refused because another request stored the same name in
    /// the meantime made nothing: the run must not adopt that request's row
    /// as its own, so its auto-undo never deletes it.
    #[tokio::test]
    async fn a_refused_certificate_create_never_adopts_a_competing_row() {
        let ops = Fake {
            reachable: true,
            fail: vec!["start_certificate"],
            ..Default::default()
        };
        let address = "myapp.example.com";
        // What a lookup by name would find: the row another operator's
        // request created after the run recorded its intent.
        ops.exists(
            &Intent::Certificate {
                domain: address.into(),
            },
            RunResource::Certificate {
                domain: address.into(),
                domain_id: Some(91),
            },
        );
        let input = RunInput {
            option: PlanOptionKind::DirectManualDns,
            steps: steps(&[StepKind::IssueCertificate]),
            new_tunnel: None,
            token: None,
            direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
            direct_on_worker: Some(true),
            acme_email: Some("ops@example.com".into()),
            ..token_input()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed, "{:?}", record.error);
        assert!(
            !record
                .created()
                .iter()
                .any(|r| matches!(r, RunResource::Certificate { .. })),
            "{:?}",
            record.created()
        );
        assert!(
            !ops.calls()
                .iter()
                .any(|c| c.starts_with("delete_certificate")),
            "the failed run's undo deleted another request's row: {:?}",
            ops.calls()
        );
    }

    /// A run interrupted after recording its intent to create a
    /// certificate record, but before recording the row's id, cannot show
    /// which row it made: recovery records nothing made, whatever row a
    /// lookup by name would find.
    #[tokio::test]
    async fn a_pending_certificate_resolves_to_nothing_made() {
        let ops = Fake::default();
        let intent = Intent::Certificate {
            domain: "myapp.example.com".into(),
        };
        ops.exists(
            &intent,
            RunResource::Certificate {
                domain: "myapp.example.com".into(),
                domain_id: Some(91),
            },
        );
        let now = chrono::Utc::now();
        let mut entry = JournalEntry::pending(intent.key(7), intent, now);
        let resolution = resolve_pending(&mut entry, &ops, 7, now).await;
        assert_eq!(resolution, Resolution::Absent);
        assert_eq!(entry.state, JournalState::Absent);
        assert_eq!(entry.resource, None);
    }

    /// An address whose own certificate record covers nothing (expired, or
    /// never issued) has it renewed in place: the run does not create it,
    /// journal it, or delete it on undo, whether issuing succeeds or fails.
    #[tokio::test]
    async fn an_existing_certificate_record_is_renewed_and_never_undone() {
        for fails in [false, true] {
            let ops = Fake {
                reachable: true,
                certificate: CertificateState::Recorded,
                fail: if fails {
                    vec!["finish_certificate"]
                } else {
                    Vec::new()
                },
                ..Default::default()
            };
            let input = RunInput {
                option: PlanOptionKind::DirectManualDns,
                steps: steps(&[StepKind::IssueCertificate]),
                new_tunnel: None,
                token: None,
                direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
                direct_on_worker: Some(true),
                acme_email: Some("ops@example.com".into()),
                ..token_input()
            };
            let record = execute(&input, &ops, &Saved::default(), timing()).await;
            let calls = ops.calls();
            assert!(
                calls.iter().any(|c| c.starts_with("issue over")),
                "{calls:?}"
            );
            assert!(
                !calls.iter().any(|c| c.starts_with("challenge ")),
                "the record was created again: {calls:?}"
            );
            assert!(
                !record
                    .created()
                    .iter()
                    .any(|r| matches!(r, RunResource::Certificate { .. })),
                "{:?}",
                record.created()
            );
            assert_eq!(
                record.steps[0].status == RunStepStatus::Done,
                !fails,
                "{:?}",
                record.steps
            );
            let mut journal = record.journal.clone();
            undo(&mut journal, &ops, 0, &Journaled::default()).await;
            assert!(
                !ops.calls()
                    .iter()
                    .any(|c| c.starts_with("delete_certificate")),
                "undo deleted a record the run did not create: {:?}",
                ops.calls()
            );
        }
    }

    fn private_input(run_id: i32) -> RunInput {
        RunInput {
            run_id,
            option: PlanOptionKind::PrivateWorker,
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::SetDnsRecord,
                StepKind::IssueCertificate,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            direct: Some(("homelab".into(), "100.101.102.103".parse().expect("ip"))),
            dns_before: PlannedRecord::Absent,
            certificate_challenge: Some("dns-01".into()),
            audience: Some((
                AddressAudience {
                    audience: Audience::Private,
                    network_range: Some("100.64.0.0/10".into()),
                    private_node_id: Some(2),
                    private_listener: Some("100.101.102.103".into()),
                    ..AddressAudience::default()
                },
                AddressAudience::public(),
            )),
            acme_email: Some("ops@example.com".into()),
            ..token_input()
        }
    }

    /// ADR 064 D5: a private run points DNS at the worker's private
    /// listener, issues over DNS-01 only, and records the audience with
    /// its range; undoing it removes the address it attached without
    /// making it public first.
    #[tokio::test]
    async fn a_private_run_points_at_the_listener_and_undo_never_makes_it_public() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(&private_input(12), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let calls = ops.calls();
        assert!(
            calls.contains(&"write_dns_record 100.101.102.103 Some(12)".to_string()),
            "{calls:?}"
        );
        assert!(calls.contains(&"challenge dns-01".to_string()), "{calls:?}");
        // Issued over DNS-01 too, which publishes the challenge record:
        // validating without it fails for every new hostname.
        assert!(
            calls.contains(&"issue over dns-01".to_string()),
            "{calls:?}"
        );
        // The address is attached private: the audience is set with the
        // row, before DNS leads anyone there.
        let audience_at = calls
            .iter()
            .position(|c| c == "attach_domain as private to 100.64.0.0/10")
            .expect("attached private");
        let dns_at = calls
            .iter()
            .position(|c| c.starts_with("write_dns_record"))
            .expect("dns written");
        assert!(audience_at < dns_at, "{calls:?}");

        let mut journal = record.journal.clone();
        let undo_ops = Fake::default();
        *undo_ops.dns.lock().expect("lock") = ops.dns.lock().expect("lock").clone();
        let outcome = undo(&mut journal, &undo_ops, 12, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        let undone = undo_ops.calls();
        assert!(
            !undone.iter().any(|c| c.starts_with("set_address_audience")),
            "an address being removed is never made public first: {undone:?}"
        );
        assert!(
            undone.iter().any(|c| c.starts_with("detach_domain")),
            "{undone:?}"
        );
        assert!(
            undone.iter().any(|c| c.starts_with("remove_dns_record")),
            "{undone:?}"
        );
    }

    /// Undo puts an existing address's audience back only while it still
    /// holds what the run set: one changed since, by anyone, is left as it
    /// is and undo stops there.
    #[tokio::test]
    async fn undo_never_reverts_an_audience_changed_after_the_run() {
        let ops = Fake {
            reachable: true,
            existing_domain: Some((51, 7)),
            ..Default::default()
        };
        let record = execute(&private_input(13), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let set = ops
            .audience
            .lock()
            .expect("lock")
            .clone()
            .expect("audience set");

        // Still what the run set: it goes back to public.
        let mut journal = record.journal.clone();
        let undo_ops = Fake::default();
        *undo_ops.dns.lock().expect("lock") = ops.dns.lock().expect("lock").clone();
        *undo_ops.audience.lock().expect("lock") = Some(set.clone());
        let outcome = undo(&mut journal, &undo_ops, 13, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert!(
            undo_ops
                .calls()
                .contains(&"set_address_audience public".to_string()),
            "{:?}",
            undo_ops.calls()
        );

        // Changed since: left alone, and undo stops on it.
        let mut journal = record.journal.clone();
        let undo_ops = Fake::default();
        *undo_ops.dns.lock().expect("lock") = ops.dns.lock().expect("lock").clone();
        *undo_ops.audience.lock().expect("lock") = Some(AddressAudience {
            network_range: Some("10.0.0.0/8".into()),
            ..set
        });
        let outcome = undo(&mut journal, &undo_ops, 13, &Journaled::default()).await;
        assert!(
            matches!(outcome.stopped, Some(Stop::Conflict(_))),
            "{:?}",
            outcome.stopped
        );
        assert!(
            !undo_ops
                .calls()
                .iter()
                .any(|c| c.starts_with("set_address_audience")),
            "{:?}",
            undo_ops.calls()
        );
    }

    fn was() -> DnsRecordState {
        record("198.51.100.1", None, "before")
    }

    /// ADR 064 D4: the set-DNS step re-reads the record just before
    /// writing; changed since the plan, it writes nothing and stops naming
    /// the new value.
    #[tokio::test]
    async fn a_record_changed_after_planning_is_never_written_over() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        // Same content, but edited (and put back) since: still changed.
        *ops.dns.lock().expect("lock") = Some(record("198.51.100.7", None, "edited"));
        let input = direct_input(9, PlannedRecord::Present { record: was() });
        let record_after = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record_after.state, RunState::Conflict);
        let error = record_after.error.clone().expect("error");
        assert!(
            error.contains(
                "changed at your DNS provider after this plan was made: it is now A \
                            198.51.100.7"
            ),
            "{error}"
        );
        assert!(error.contains("Temps wrote nothing"));
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));
        // Nothing is undone: undo could put back what someone just changed.
        assert!(record_after.undo.is_empty());
        // The conflict was found before writing, so undo has nothing to put
        // back for it and goes past it.
        let mut journal = record_after.journal.clone();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert!(ops.calls().contains(&"detach_domain 50".to_string()));

        // A record that appeared where the plan saw none: the same.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(was());
        let record_after = execute(
            &direct_input(9, PlannedRecord::Absent),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record_after.state, RunState::Conflict);
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));

        // Keep: resuming skips the record. Overwrite: it is set, with the
        // value there now journaled as `before`.
        let mut kept = record_after.clone();
        let key = kept.conflicts()[0].key.clone();
        decide(&mut kept.journal, &key, Decision::Keep, false).expect("decided");
        let ops_keep = Fake {
            reachable: true,
            ..Default::default()
        };
        *ops_keep.dns.lock().expect("lock") = Some(was());
        let input = direct_input(9, PlannedRecord::Absent);
        let resumed = resume(&input, kept, &ops_keep, &Saved::default(), timing()).await;
        assert_eq!(resumed.state, RunState::Succeeded);
        assert!(!ops_keep
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));

        let mut overwrite = record_after;
        decide(&mut overwrite.journal, &key, Decision::Overwrite, false).expect("decided");
        let ops_over = Fake {
            reachable: true,
            ..Default::default()
        };
        *ops_over.dns.lock().expect("lock") = Some(was());
        let resumed = resume(&input, overwrite, &ops_over, &Saved::default(), timing()).await;
        assert_eq!(resumed.state, RunState::Succeeded);
        assert!(ops_over
            .calls()
            .contains(&"write_dns_record 203.0.113.5 Some(9)".to_string()));
        assert!(resumed.created().iter().any(|r| matches!(
            r,
            RunResource::DnsChange { before, after, .. }
                if before.content == "198.51.100.1" && after == "203.0.113.5"
        )));
    }

    /// ADR 064 D4: a change journals the value read just before the write
    /// and the one it writes, stamped with the run's marker; undo puts the
    /// old one back only while the record holds exactly this run's.
    #[tokio::test]
    async fn undo_restores_a_changed_record_only_while_it_holds_what_the_run_wrote() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        *ops.dns.lock().expect("lock") = Some(was());
        let input = direct_input(9, PlannedRecord::Present { record: was() });
        let done_run = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(done_run.state, RunState::Succeeded);
        assert!(ops
            .calls()
            .contains(&"write_dns_record 203.0.113.5 Some(9)".to_string()));
        let change = done_run
            .journal
            .iter()
            .find(|e| matches!(e.intent, Intent::DnsChange { .. }))
            .expect("change journaled");
        let Intent::DnsChange { before, after, .. } = &change.intent else {
            unreachable!()
        };
        assert_eq!(before, &was());
        assert_eq!(after, "203.0.113.5");

        // Untouched since: restored, and its earlier marker with it.
        let mut journal = done_run.journal.clone();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(ops
            .calls()
            .contains(&"write_dns_record 198.51.100.1 None".to_string()));
        assert!(outcome
            .results
            .iter()
            .any(|r| r.label == "Put myapp.example.com back to A 198.51.100.1"));

        // Changed again since: nothing written, undo pauses there, and the
        // older step (the custom domain) is left alone.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("192.0.2.44", None, "later"));
        let mut journal = done_run.journal.clone();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        let Some(Stop::Conflict(why)) = &outcome.stopped else {
            panic!("expected a conflict, got {:?}", outcome.stopped);
        };
        assert!(why.contains("it is now A 192.0.2.44"), "{why}");
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));
        assert!(!ops.calls().iter().any(|c| c.starts_with("detach_domain")));

        // Skip it: the rest is undone, the record left as they set it.
        let key = journal
            .iter()
            .find(|e| e.state == JournalState::Conflict)
            .expect("conflict")
            .key
            .clone();
        let mut skipped = journal.clone();
        decide(&mut skipped, &key, Decision::Keep, true).expect("decided");
        let outcome = undo(&mut skipped, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));
        assert!(ops.calls().contains(&"detach_domain 50".to_string()));
        assert_eq!(
            skipped
                .iter()
                .find(|e| e.key == key)
                .expect("entry")
                .undo_decision,
            Some(Decision::Keep)
        );

        // Restore anyway: journaled, and written.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("192.0.2.44", None, "later"));
        decide(&mut journal, &key, Decision::Overwrite, true).expect("decided");
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none());
        assert!(ops
            .calls()
            .contains(&"write_dns_record 198.51.100.1 None".to_string()));
    }

    fn pending_change(since: temps_core::DBDateTime) -> JournalEntry {
        let intent = Intent::DnsChange {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            before: was(),
            after: "203.0.113.5".into(),
        };
        JournalEntry::pending(intent.key(9), intent, since)
    }

    /// ADR 064 D4: reconciling a change: this run's after with its marker
    /// is done; still the before is a write that did not land (confirmed by
    /// two misses a settle delay apart), retried through the pre-write
    /// check; anything else is a conflict nothing touches.
    #[tokio::test]
    async fn reconciling_a_change_tells_done_retry_and_conflict_apart() {
        let now = chrono::Utc::now();
        let since = now - chrono::Duration::minutes(2);

        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(9), "written"));
        let mut journal = vec![pending_change(since)];
        let out = reconcile_journal(&mut journal, &ops, 9, now).await;
        assert_eq!(out.resolved, 1);
        assert_eq!(journal[0].state, JournalState::Done);
        assert!(matches!(
            journal[0].resource,
            Some(RunResource::DnsChange { .. })
        ));

        // The same content written by another run is not this run's.
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("203.0.113.5", Some(8), "written"));
        let mut journal = vec![pending_change(since)];
        reconcile_journal(&mut journal, &ops, 9, now).await;
        assert_eq!(journal[0].state, JournalState::Conflict);

        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(record("192.0.2.44", None, "later"));
        let mut journal = vec![pending_change(since)];
        let out = reconcile_journal(&mut journal, &ops, 9, now).await;
        assert_eq!(out.conflicts, 1);
        assert_eq!(journal[0].state, JournalState::Conflict);
        assert_eq!(
            journal[0].conflict.as_deref(),
            Some("A 192.0.2.44 (set by Temps)")
        );

        // Still the before content: absent only after a second look.
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        *ops.dns.lock().expect("lock") = Some(was());
        let mut journal = vec![pending_change(since)];
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, now).await.pending,
            1
        );
        assert_eq!(journal[0].first_miss_at, Some(now));
        let later = now + chrono::Duration::seconds(31);
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, later)
                .await
                .resolved,
            1
        );
        assert_eq!(journal[0].state, JournalState::Absent);
        // ...and a resume retries it through the pre-write check.
        let input = direct_input(9, PlannedRecord::Present { record: was() });
        let mut stopped = RunRecord::new(&input.steps);
        stopped.journal = journal;
        stopped.state = RunState::Interrupted;
        let resumed = resume(&input, stopped, &ops, &Saved::default(), timing()).await;
        assert_eq!(resumed.state, RunState::Succeeded);
        let calls = ops.calls();
        let read = calls
            .iter()
            .rposition(|c| c == "read_dns_record")
            .expect("read");
        let write = calls
            .iter()
            .position(|c| c == "write_dns_record 203.0.113.5 Some(9)")
            .expect("written");
        assert!(read < write);
    }

    /// ADR 064 D4: a miss proves nothing until the create's timeout and a
    /// settle delay have passed and a second miss confirms it; until then
    /// the step stays pending and the create is never repeated.
    #[tokio::test]
    async fn an_ambiguous_miss_never_creates_the_record_twice() {
        // The write timed out; nothing is visible yet.
        let ops = Fake {
            fail: vec!["write_dns_record"],
            ..Default::default()
        };
        let input = direct_input(9, PlannedRecord::Absent);
        let failed = execute(&input, &ops, &Saved::default(), timing()).await;
        let writes = |ops: &Fake| {
            ops.calls()
                .iter()
                .filter(|c| c.starts_with("write_dns_record"))
                .count()
        };
        assert_eq!(writes(&ops), 1);
        // Undo cannot go past a step it cannot tell about.
        assert_eq!(failed.state, RunState::Recovering, "{:?}", failed.error);
        assert!(failed.has_pending());
        assert!(!ops.calls().iter().any(|c| c.starts_with("detach_domain")));

        // A resume while it is still ambiguous waits; it never writes again.
        let mut stopped = failed.clone();
        stopped.state = RunState::Interrupted;
        let ops = Fake::default();
        let resumed = resume(&input, stopped, &ops, &Saved::default(), timing()).await;
        assert_eq!(resumed.state, RunState::Waiting);
        assert!(resumed.error.expect("why").contains("never makes it twice"));
        assert_eq!(writes(&ops), 0);

        // The reconciler: too soon, a first miss, too soon again, confirmed.
        let mut journal = failed.journal.clone();
        let entry = journal
            .iter()
            .find(|e| e.state == JournalState::Pending)
            .expect("pending")
            .clone();
        let since = entry.pending_since.expect("since");
        let at = |s: i64| since + chrono::Duration::seconds(s);
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, at(10))
                .await
                .pending,
            1
        );
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, at(61))
                .await
                .pending,
            1
        );
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, at(80))
                .await
                .pending,
            1
        );
        assert_eq!(
            reconcile_journal(&mut journal, &ops, 9, at(92))
                .await
                .resolved,
            1
        );
        assert!(!journal.iter().any(|e| e.state == JournalState::Pending));
        assert_eq!(writes(&ops), 0);

        // Still unresolved after an hour, it says what to check by hand.
        let mut journal = failed.journal.clone();
        let broken = Fake {
            fail: vec!["read_dns_record"],
            ..Default::default()
        };
        let out = reconcile_journal(&mut journal, &broken, 9, at(3700)).await;
        assert_eq!(out.pending, 1);
        assert!(out.check_by_hand[0].contains("Check the A record for `myapp.example.com`"));
    }

    /// A tunnel's lookup is its Temps row, saved before Cloudflare is
    /// asked: authoritative at once.
    #[test]
    fn a_tunnel_lookup_is_authoritative_and_dns_follows_the_two_miss_rule() {
        assert_eq!(
            Intent::Connector { name: "t".into() }.authority(),
            LookupAuthority::Immediate
        );
        assert!(matches!(
            Intent::DnsRecord {
                hostname: "a".into(),
                label: String::new(),
                record_type: "A".into()
            }
            .authority(),
            LookupAuthority::Settled { .. }
        ));
    }

    #[tokio::test]
    async fn a_missing_permission_stops_before_anything_is_created() {
        let ops = Fake {
            fail: vec!["check_token"],
            ..Default::default()
        };
        let record = execute(&token_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed);
        assert!(record.created().is_empty());
        assert!(record
            .error
            .expect("error")
            .contains("The token lacks Zone · DNS · Edit"));
        assert!(!ops.calls().contains(&"save_dns_provider".to_string()));
    }

    #[tokio::test]
    async fn slow_publication_keeps_everything_and_waits() {
        let ops = Fake {
            published_after: usize::MAX,
            ..Default::default()
        };
        let record = execute(&token_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Waiting);
        assert_eq!(record.created().len(), 5);
        assert!(record.undo.is_empty());
        assert!(record.error.expect("reason").contains("Not published yet"));
        let check = record.steps.last().expect("step");
        assert_eq!(check.status, RunStepStatus::Pending);
    }

    #[tokio::test]
    async fn a_direct_run_sets_dns_and_issues_the_certificate() {
        let ops = Fake {
            reachable: true,
            resolves: true,
            ..Default::default()
        };
        let input = RunInput {
            option: PlanOptionKind::DirectManagedDns,
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetDnsRecord,
                StepKind::IssueCertificate,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            direct: Some(("edge-1".into(), "203.0.113.5".parse().expect("ip"))),
            acme_email: Some("ops@example.com".into()),
            ..token_input()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            record.created(),
            vec![
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into()
                },
                RunResource::DnsRecord {
                    hostname: "myapp.example.com".into(),
                    label: "myapp".into(),
                    record_type: "A".into(),
                    content: Some("203.0.113.5".into()),
                },
                RunResource::Certificate {
                    domain: "myapp.example.com".into(),
                    domain_id: Some(FAKE_CERTIFICATE_ROW),
                },
            ]
        );

        // Without an email the certificate step fails and everything goes.
        let ops = Fake::default();
        let record = execute(
            &RunInput {
                acme_email: None,
                ..input.clone()
            },
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Failed);
        assert!(ops
            .calls()
            .contains(&"remove_dns_record myapp.example.com myapp A".to_string()));
    }

    #[tokio::test]
    async fn a_dns_record_the_user_has_not_added_yet_waits() {
        let ops = Fake::default();
        let input = RunInput {
            option: PlanOptionKind::DirectManualDns,
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::ShowDnsRecord,
                StepKind::IssueCertificate,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            direct: Some(("control-plane".into(), "203.0.113.5".parse().expect("ip"))),
            ..token_input()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Waiting);
        assert_eq!(record.created().len(), 1);
        assert!(record
            .error
            .expect("reason")
            .contains("Add an A record for myapp.example.com pointing at 203.0.113.5"));
    }

    #[tokio::test]
    async fn every_creating_call_is_journaled_pending_first() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let sink = Saved::default();
        execute(&token_input(), &ops, &sink, timing()).await;
        let saved = sink.0.lock().expect("lock");
        // The tunnel's entry was stored pending before it was created, and
        // done after.
        let key = Intent::Connector {
            name: "example-com".into(),
        }
        .key(0);
        let states: Vec<JournalState> = saved
            .iter()
            .filter_map(|r| r.journal.iter().find(|e| e.key == key).map(|e| e.state))
            .collect();
        assert_eq!(states.first(), Some(&JournalState::Pending));
        assert_eq!(states.last(), Some(&JournalState::Done));
    }

    #[tokio::test]
    async fn nothing_is_created_when_the_pending_entry_cannot_be_stored() {
        let ops = Fake::default();
        let sink = Saved(Mutex::new(Vec::new()), true);
        let record = execute(&token_input(), &ops, &sink, timing()).await;
        assert_eq!(record.state, RunState::Failed);
        assert!(!ops.calls().contains(&"save_dns_provider".to_string()));
        let error = record.error.expect("error");
        assert!(error.contains("could not record"), "{error}");
    }

    #[tokio::test]
    async fn a_resume_finds_what_an_interrupted_attempt_made_instead_of_making_it_twice() {
        // Temps stopped after the tunnel was created but before its entry
        // was marked done.
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let input = token_input();
        let mut record = RunRecord::new(&input.steps);
        record.journal = vec![
            done(
                Intent::DnsProvider {
                    name: "Cloudflare example.com".into(),
                },
                RunResource::DnsProvider {
                    id: 30,
                    name: "Cloudflare example.com".into(),
                },
            ),
            done(
                Intent::ManagedDomain {
                    provider_id: 30,
                    domain: "example.com".into(),
                },
                RunResource::ManagedDomain {
                    provider_id: 30,
                    domain: "example.com".into(),
                },
            ),
            JournalEntry {
                state: JournalState::Pending,
                resource: None,
                ..done(
                    Intent::Connector {
                        name: "example-com".into(),
                    },
                    RunResource::Connector {
                        id: 0,
                        name: String::new(),
                    },
                )
            },
        ];
        for step in record.steps.iter_mut().take(3) {
            step.status = RunStepStatus::Done;
        }
        record.state = RunState::Interrupted;
        ops.exists(
            &Intent::Connector {
                name: "example-com".into(),
            },
            RunResource::Connector {
                id: 40,
                name: "example-com".into(),
            },
        );
        let record = resume(&input, record, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert!(!ops.calls().contains(&"create_tunnel".to_string()));
        assert!(!ops.calls().contains(&"save_dns_provider".to_string()));
        // The found tunnel carries on: it is routed and waited for.
        assert!(ops.calls().contains(&"route_hostname 40".to_string()));
        assert_eq!(record.created().len(), 5);
        assert!(!record.has_pending());
    }

    #[tokio::test]
    async fn the_reconciler_resolves_pending_entries_by_lookup() {
        let ops = Fake::default();
        let tunnel = Intent::Connector { name: "t".into() };
        let domain = Intent::CustomDomain {
            domain: "myapp.example.com".into(),
            environment_id: 7,
        };
        ops.exists(
            &tunnel,
            RunResource::Connector {
                id: 40,
                name: "t".into(),
            },
        );
        let pending =
            |intent: Intent| JournalEntry::pending(intent.key(0), intent, chrono::Utc::now());
        let mut journal = vec![pending(tunnel), pending(domain)];
        let out = reconcile_journal(&mut journal, &ops, 0, chrono::Utc::now()).await;
        assert_eq!(out.resolved, 2);
        assert_eq!(journal[0].state, JournalState::Done);
        assert_eq!(journal[1].state, JournalState::Absent);

        // When the lookup itself fails the entry stays pending.
        let broken = Fake {
            fail: vec!["find"],
            ..Default::default()
        };
        let mut journal = vec![pending(Intent::Connector { name: "t".into() })];
        let out = reconcile_journal(&mut journal, &broken, 0, chrono::Utc::now()).await;
        assert_eq!(out.pending, 1);
        assert_eq!(journal[0].state, JournalState::Pending);
        // ...and backs off before looking again.
        assert_eq!(journal[0].failed_lookups, 1);
        assert!(journal[0].next_lookup_at.is_some());
    }

    #[tokio::test]
    async fn a_confirmed_route_records_and_undo_restores_the_previous_choice() {
        let ops = Fake {
            choice: Some(None),
            reachable: true,
            ..Default::default()
        };
        let input = RunInput {
            option: PlanOptionKind::ExistingTunnel,
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::RouteHostname,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            tunnel: Some(NamedId {
                id: 41,
                name: "homelab".into(),
            }),
            new_tunnel: None,
            token: None,
            route_confirmed: true,
            ..token_input()
        };
        let mut record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert!(record.created().contains(&RunResource::HostnameChoice {
            hostname: "myapp.example.com".into(),
            connector_id: 41,
            previous: PreviousChoice::Off,
        }));
        // The write is conditional on the choice the run read, so one made
        // meanwhile is never replaced unseen.
        assert_eq!(*ops.route_expected.lock().unwrap(), Some(Some(None)));
        let results = undo(&mut record.journal, &ops, 0, &Journaled::default())
            .await
            .results;
        assert!(results.iter().all(|r| r.ok));
        assert!(ops
            .calls()
            .contains(&"restore_hostname_choice myapp.example.com Off".to_string()));
        assert!(record.created().is_empty());

        // Unconfirmed, another choice is never overridden.
        let ops = Fake {
            choice: Some(None),
            ..Default::default()
        };
        let record = execute(
            &RunInput {
                route_confirmed: false,
                ..input
            },
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Failed);
        assert!(!ops.calls().iter().any(|c| c.starts_with("route_hostname")));
    }

    /// The confirmation covers the choice the plan showed. A different one
    /// made after apply (here: another tunnel, where the plan saw "no
    /// tunnel") is kept, never replaced under that confirmation.
    #[tokio::test]
    async fn a_confirmed_route_keeps_a_choice_made_after_apply() {
        let input = RunInput {
            option: PlanOptionKind::ExistingTunnel,
            steps: steps(&[StepKind::AttachDomain, StepKind::RouteHostname]),
            tunnel: Some(NamedId {
                id: 41,
                name: "homelab".into(),
            }),
            new_tunnel: None,
            token: None,
            route_confirmed: true,
            planned_choice: Some(PreviousChoice::Off),
            ..token_input()
        };
        let ops = Fake {
            choice: Some(Some(7)),
            ..Default::default()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed);
        assert!(!ops.calls().iter().any(|c| c.starts_with("route_hostname")));

        // Still the choice the plan showed: the confirmed change goes ahead.
        let ops = Fake {
            choice: Some(None),
            ..Default::default()
        };
        execute(&input, &ops, &Saved::default(), timing()).await;
        assert!(ops.calls().contains(&"route_hostname 41".to_string()));

        // Nothing was chosen when planned, and someone chose since.
        let ops = Fake {
            choice: Some(Some(7)),
            ..Default::default()
        };
        let record = execute(
            &RunInput {
                route_confirmed: false,
                planned_choice: Some(PreviousChoice::Automatic),
                ..input
            },
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Failed);
        assert!(!ops.calls().iter().any(|c| c.starts_with("route_hostname")));
    }

    fn edge_input() -> RunInput {
        RunInput {
            option: PlanOptionKind::ExistingTunnel,
            steps: steps(&[
                StepKind::RedirectToHttps,
                StepKind::StandardPortsOnly,
                StepKind::AttachDomain,
                StepKind::SetHttpPolicy,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            tunnel: Some(NamedId {
                id: 41,
                name: "homelab".into(),
            }),
            new_tunnel: None,
            token: None,
            http_policy: Some(HttpPolicy::HttpsOnly),
            ..token_input()
        }
    }

    /// `edge_input` for `policy`, with the steps the plan gives it.
    fn policy_input(policy: HttpPolicy) -> RunInput {
        let mut input = RunInput {
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            http_policy: Some(policy),
            ..edge_input()
        };
        super::super::plan::place_http_policy_steps(&mut input.steps, "myapp.example.com", policy);
        input
    }

    fn rule_calls(ops: &Fake) -> Vec<String> {
        ops.calls()
            .into_iter()
            .filter(|c| c.starts_with("create_edge_rule"))
            .collect()
    }

    /// ADR 070 D1: with HTTPS only off, no rule is created or journaled;
    /// the choice is recorded on the address.
    #[tokio::test]
    async fn turning_https_only_off_creates_no_rule_and_records_the_choice() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(
            &policy_input(HttpPolicy::AllowAll),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded);
        assert!(rule_calls(&ops).is_empty(), "{:?}", ops.calls());
        assert!(!record
            .journal
            .iter()
            .any(|e| matches!(e.intent, Intent::EdgeRule { .. })));
        assert!(record.created().contains(&RunResource::HttpPolicy {
            hostname: "myapp.example.com".into(),
            before: None,
            after: HttpPolicy::AllowAll,
        }));
        assert_eq!(
            *ops.http_policy.lock().expect("lock"),
            Some(HttpPolicy::AllowAll)
        );

        // Plain HTTP on 80 only: the port rule, and no redirect.
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(
            &policy_input(HttpPolicy::AllowHttp),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            rule_calls(&ops),
            vec!["create_edge_rule myapp.example.com StandardPorts via Some(41)".to_string()]
        );
        assert_eq!(
            edge_created(&record),
            vec![(EdgeRulePurpose::StandardPorts, "rule-1".to_string())]
        );
    }

    /// ADR 070 D1: HTTPS only creates both rules and records the choice.
    #[tokio::test]
    async fn https_only_creates_both_rules_and_records_the_choice() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let record = execute(
            &policy_input(HttpPolicy::HttpsOnly),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(rule_calls(&ops).len(), 2);
        assert!(ops
            .calls()
            .contains(&"set_http_policy https_only".to_string()));
        let record_step = record
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetHttpPolicy)
            .expect("the record step");
        assert_eq!(record_step.status, RunStepStatus::Done);
    }

    /// ADR 070 D1: a re-run that keeps the recorded choice records
    /// nothing new.
    #[tokio::test]
    async fn a_re_run_keeping_the_choice_records_nothing_new() {
        let ops = Fake {
            reachable: true,
            http_policy: Mutex::new(Some(HttpPolicy::AllowHttp)),
            ..Default::default()
        };
        let record = execute(
            &policy_input(HttpPolicy::AllowHttp),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded);
        let record_step = record
            .steps
            .iter()
            .find(|s| s.kind == StepKind::SetHttpPolicy)
            .expect("the record step");
        assert_eq!(record_step.status, RunStepStatus::Skipped);
        assert!(!record
            .journal
            .iter()
            .any(|e| matches!(e.intent, Intent::HttpPolicy { .. })));
        assert!(!ops.calls().iter().any(|c| c.starts_with("set_http_policy")));
        assert_eq!(
            *ops.http_policy.lock().expect("lock"),
            Some(HttpPolicy::AllowHttp)
        );
    }

    /// ADR 070 D2: undo puts the earlier choice back on an address the
    /// run did not attach, unless it was chosen again since.
    #[tokio::test]
    async fn undo_puts_the_earlier_choice_back_while_the_address_holds_this_one() {
        let input = RunInput {
            steps: steps(&[StepKind::SetHttpPolicy]),
            ..edge_input()
        };
        let ops = Fake {
            reachable: true,
            http_policy: Mutex::new(Some(HttpPolicy::AllowAll)),
            ..Default::default()
        };
        let mut record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert!(record.created().contains(&RunResource::HttpPolicy {
            hostname: "myapp.example.com".into(),
            before: Some(HttpPolicy::AllowAll),
            after: HttpPolicy::HttpsOnly,
        }));
        let mut journal = record.journal.clone();
        let outcome = undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            *ops.http_policy.lock().expect("lock"),
            Some(HttpPolicy::AllowAll)
        );
        assert!(outcome.results.iter().any(|r| r.label
            == "Put myapp.example.com back to HTTPS, plain HTTP and \
                                Cloudflare's other ports"));

        // Chosen again by a later run: left as it is.
        *ops.http_policy.lock().expect("lock") = Some(HttpPolicy::AllowHttp);
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert_eq!(
            *ops.http_policy.lock().expect("lock"),
            Some(HttpPolicy::AllowHttp)
        );
        assert!(outcome
            .results
            .iter()
            .any(|r| r.label.contains("chosen again after this run")));
    }

    fn edge_created(record: &RunRecord) -> Vec<(EdgeRulePurpose, String)> {
        record
            .created()
            .into_iter()
            .filter_map(|r| match r {
                RunResource::EdgeRule {
                    purpose, rule_id, ..
                } => Some((purpose, rule_id)),
                _ => None,
            })
            .collect()
    }

    /// ADR 070 D1/D2: both rules are journaled before the address is
    /// attached, and undo removes exactly them, newest first.
    #[tokio::test]
    async fn a_tunnel_run_adds_both_edge_rules_and_undo_removes_exactly_them() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        // A rule of the user's own for another hostname in the zone.
        ops.edge_rules.lock().expect("lock").push((
            EdgeRulePurpose::HttpsRedirect,
            EdgeRuleSeen {
                id: "user-rule".into(),
                reference: None,
                description: Some("the blog".into()),
                expression: "(http.host eq \"blog.example.com\")".into(),
                action: "redirect".into(),
                action_parameters: None,
                enabled: true,
            },
        ));
        let mut record = execute(&edge_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            edge_created(&record),
            vec![
                (EdgeRulePurpose::HttpsRedirect, "rule-2".to_string()),
                (EdgeRulePurpose::StandardPorts, "rule-3".to_string()),
            ]
        );
        let calls = ops.calls();
        let first_rule = calls
            .iter()
            .position(|c| c.starts_with("create_edge_rule"))
            .expect("a rule");
        let attach = calls
            .iter()
            .position(|c| c.starts_with("attach_domain"))
            .expect("attached");
        assert!(first_rule < attach, "{calls:?}");
        // The tunnel's DNS provider's token is the one used.
        assert!(calls.contains(
            &"create_edge_rule myapp.example.com HttpsRedirect via Some(41)".to_string()
        ));
        assert_eq!(record.steps[0].status, RunStepStatus::Done);

        let outcome = undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        let deletes: Vec<String> = ops
            .calls()
            .into_iter()
            .filter(|c| c.starts_with("delete_edge_rule"))
            .collect();
        assert_eq!(
            deletes,
            vec![
                "delete_edge_rule rule-3".to_string(),
                "delete_edge_rule rule-2".to_string()
            ]
        );
        // The user's rule is untouched.
        let left = ops.edge_rules.lock().expect("lock").clone();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].1.id, "user-rule");
    }

    /// ADR 070 D3: a token without the permission still publishes, and the
    /// step says exactly which permission is missing and whose token.
    #[tokio::test]
    async fn a_token_without_the_rule_permissions_publishes_and_says_which_is_missing() {
        let denied = |purpose: EdgeRulePurpose| EdgeRuleError {
            message: "Cloudflare refused to add the rule: Authentication error".into(),
            missing_permission: Some(purpose.permission()),
            provider: Some("Cloudflare example.com".into()),
            maybe_applied: false,
        };
        let ops = Fake {
            reachable: true,
            edge_refusals: vec![
                (
                    EdgeRulePurpose::HttpsRedirect,
                    denied(EdgeRulePurpose::HttpsRedirect),
                ),
                (
                    EdgeRulePurpose::StandardPorts,
                    denied(EdgeRulePurpose::StandardPorts),
                ),
            ],
            ..Default::default()
        };
        let record = execute(&edge_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            record.live_url.as_deref(),
            Some("https://myapp.example.com")
        );
        assert!(edge_created(&record).is_empty());
        assert!(record
            .created()
            .iter()
            .any(|r| matches!(r, RunResource::CustomDomain { .. })));
        let redirect = &record.steps[0];
        assert_eq!(redirect.status, RunStepStatus::Skipped);
        let detail = redirect.detail.as_deref().unwrap_or_default();
        assert!(
            detail.starts_with(
                "Not set up: The API token of DNS provider `Cloudflare example.com` lacks \
                 Zone · Single Redirect · Edit"
            ),
            "{detail}"
        );
        assert!(detail.contains("http://myapp.example.com still answers without encryption"));
        assert!(detail.contains("myapp.example.com is published anyway"));
        let ports = &record.steps[1];
        assert_eq!(ports.status, RunStepStatus::Skipped);
        assert!(ports
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("lacks Zone · Zone WAF · Edit")));
        // Nothing for undo to remove at Cloudflare.
        assert!(record
            .journal
            .iter()
            .filter(|e| matches!(e.intent, Intent::EdgeRule { .. }))
            .all(|e| e.state == JournalState::Absent));
    }

    /// ADR 070 D1: a rule doing the same already there is used as found,
    /// never journaled, and never removed by undo.
    #[tokio::test]
    async fn an_identical_rule_already_there_is_left_alone_by_the_run_and_its_undo() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        ops.edge_rules.lock().expect("lock").push((
            EdgeRulePurpose::HttpsRedirect,
            EdgeRuleSeen {
                id: "user-https".into(),
                reference: None,
                description: Some("mine".into()),
                expression: crate::providers::cloudflare::edge_rules::expression(
                    EdgeRulePurpose::HttpsRedirect,
                    "myapp.example.com",
                ),
                action: "redirect".into(),
                action_parameters: crate::providers::cloudflare::edge_rules::action_parameters(
                    EdgeRulePurpose::HttpsRedirect,
                ),
                enabled: true,
            },
        ));
        let mut record = execute(&edge_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.steps[0].status, RunStepStatus::Skipped);
        assert!(record.steps[0]
            .detail
            .as_deref()
            .is_some_and(|d| d.contains("(mine)")));
        assert_eq!(
            edge_created(&record),
            vec![(EdgeRulePurpose::StandardPorts, "rule-2".to_string())]
        );
        undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(!ops
            .calls()
            .contains(&"delete_edge_rule user-https".to_string()));
        assert!(ops
            .edge_rules
            .lock()
            .expect("lock")
            .iter()
            .any(|(_, r)| r.id == "user-https"));
    }

    /// ADR 070 D1/D2: a redirect with Temps' expression that sends
    /// elsewhere is not taken for Temps' rule. The run adds its own beside
    /// it, and undo pauses on the run's redirect once someone points it
    /// elsewhere, rather than deleting it.
    #[tokio::test]
    async fn a_redirect_pointed_elsewhere_is_neither_reused_nor_deleted_by_undo() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let mut elsewhere = crate::providers::cloudflare::edge_rules::action_parameters(
            EdgeRulePurpose::HttpsRedirect,
        )
        .expect("redirect");
        elsewhere["from_value"]["target_url"]["expression"] =
            serde_json::json!("concat(\"http://elsewhere.example.net\", http.request.uri.path)");
        ops.edge_rules.lock().expect("lock").push((
            EdgeRulePurpose::HttpsRedirect,
            EdgeRuleSeen {
                id: "user-elsewhere".into(),
                reference: None,
                description: Some("mine".into()),
                expression: crate::providers::cloudflare::edge_rules::expression(
                    EdgeRulePurpose::HttpsRedirect,
                    "myapp.example.com",
                ),
                action: "redirect".into(),
                action_parameters: Some(elsewhere.clone()),
                enabled: true,
            },
        ));
        let mut record = execute(&edge_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert_eq!(
            edge_created(&record),
            vec![
                (EdgeRulePurpose::HttpsRedirect, "rule-2".to_string()),
                (EdgeRulePurpose::StandardPorts, "rule-3".to_string()),
            ]
        );
        for (_, rule) in ops.edge_rules.lock().expect("lock").iter_mut() {
            if rule.id == "rule-2" {
                rule.action_parameters = Some(elsewhere.clone());
            }
        }
        let outcome = undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Conflict(why)) if why.contains("elsewhere.example.net")),
            "{outcome:?}"
        );
        let calls = ops.calls();
        assert!(!calls.contains(&"delete_edge_rule rule-2".to_string()));
        assert!(!calls.contains(&"delete_edge_rule user-elsewhere".to_string()));
    }

    /// ADR 070 D2: a rule edited after the run pauses undo; keep leaves it,
    /// delete anyway removes it.
    #[tokio::test]
    async fn undo_pauses_on_an_edge_rule_someone_edited() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let mut record = execute(&edge_input(), &ops, &Saved::default(), timing()).await;
        for (_, rule) in ops.edge_rules.lock().expect("lock").iter_mut() {
            if rule.id == "rule-2" {
                rule.expression =
                    "(http.host eq \"myapp.example.com\" and ip.src.country eq \"FR\")".into();
            }
        }
        let outcome = undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Conflict(why)) if why.contains("was changed in Cloudflare")),
            "{outcome:?}"
        );
        assert!(!ops.calls().contains(&"delete_edge_rule rule-2".to_string()));
        let key = record
            .journal
            .iter()
            .find(|e| e.state == JournalState::Conflict)
            .map(|e| e.key.clone())
            .expect("a conflict");

        let mut kept = record.journal.clone();
        decide(&mut kept, &key, Decision::Keep, true).expect("decide");
        let outcome = undo(&mut kept, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert!(!ops.calls().contains(&"delete_edge_rule rule-2".to_string()));

        decide(&mut record.journal, &key, Decision::Overwrite, true).expect("decide");
        let outcome = undo(&mut record.journal, &ops, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{outcome:?}");
        assert!(ops.calls().contains(&"delete_edge_rule rule-2".to_string()));
    }

    /// ADR 068 D5's tunnel fix: one run turns the tunnel's environment
    /// hosts on, and undo turns them off again.
    #[tokio::test]
    async fn environment_hosts_are_turned_on_by_a_run_and_off_by_its_undo() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let input = RunInput {
            option: PlanOptionKind::TunnelEnvironmentHosts,
            address: "myapp-production.example.com".into(),
            steps: steps(&[
                StepKind::PublishEnvironmentHosts,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            tunnel: Some(NamedId {
                id: 41,
                name: "homelab".into(),
            }),
            new_tunnel: None,
            token: None,
            ..token_input()
        };
        let mut record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert!(ops
            .calls()
            .contains(&"set_environment_hosts 41 true".to_string()));
        assert!(record.created().contains(&RunResource::EnvironmentHosts {
            connector_id: 41,
            name: "homelab".into(),
        }));
        let results = undo(&mut record.journal, &ops, 0, &Journaled::default())
            .await
            .results;
        assert!(results.iter().all(|r| r.ok), "{results:?}");
        assert!(ops
            .calls()
            .contains(&"set_environment_hosts 41 false".to_string()));
        assert!(record.created().is_empty());
    }

    /// Already on (another run, or the tunnel page): nothing is recorded,
    /// so undoing this run never turns off what it did not turn on.
    #[tokio::test]
    async fn environment_hosts_already_on_are_left_to_whoever_turned_them_on() {
        let ops = Fake {
            reachable: true,
            environment_hosts: Mutex::new(true),
            ..Default::default()
        };
        let input = RunInput {
            option: PlanOptionKind::TunnelEnvironmentHosts,
            address: "myapp-production.example.com".into(),
            steps: steps(&[
                StepKind::PublishEnvironmentHosts,
                StepKind::WaitForPublication,
                StepKind::CheckReachability,
            ]),
            tunnel: Some(NamedId {
                id: 41,
                name: "homelab".into(),
            }),
            new_tunnel: None,
            token: None,
            ..token_input()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded);
        assert!(record.created().is_empty());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("set_environment_hosts")));
    }

    /// `reachability_runs.context` stores the run input and a resume reads
    /// it back (ADR-117 D5): every way in's fixture, as paths and types.
    #[test]
    fn a_stored_run_input_keeps_its_shape() {
        use crate::reachability::wire_shape::{assert_golden, paths};
        let inputs = [
            token_input(),
            access_input(None),
            access_input(Some(access_app_named(
                "app-1",
                "Grafana",
                "app.example.com",
                "p",
            ))),
            direct_input(7, PlannedRecord::default()),
            private_input(7),
            edge_input(),
            policy_input(HttpPolicy::HttpsOnly),
            serve_input(),
            service_input(),
        ];
        let mut shape = std::collections::BTreeSet::new();
        for input in &inputs {
            let stored = serde_json::to_value(input).expect("a run input serializes");
            paths(&stored, &mut shape);
            let back: RunInput =
                serde_json::from_value(stored.clone()).expect("a stored run input reads back");
            assert_eq!(serde_json::to_value(&back).expect("serializes"), stored);
        }
        let actual = shape.into_iter().collect::<Vec<_>>().join("\n") + "\n";
        assert_golden(
            "run_input.txt",
            include_str!("wire_shape/run_input.txt"),
            &actual,
        );
    }

    /// A run stored before `direct_on_worker` existed reads it back unset,
    /// and its listener comes from what it stored: the direct ingress's
    /// name, or the private node in its audience.
    #[test]
    fn a_run_stored_without_direct_on_worker_keeps_its_listener() {
        let stored_without_flag = |input: RunInput| {
            let mut stored = serde_json::to_value(input).expect("a run input serializes");
            let removed = stored
                .as_object_mut()
                .and_then(|fields| fields.remove("direct_on_worker"));
            assert!(removed.is_some());
            let back: RunInput = serde_json::from_value(stored).expect("an older stored run reads");
            assert_eq!(back.direct_on_worker, None);
            back
        };
        // A worker's direct ingress, by its name.
        let worker = stored_without_flag(direct_input(7, PlannedRecord::default()));
        assert_eq!(worker.direct_listener(), Listener::Worker);
        // The control plane's direct ingress.
        let mut control_plane = direct_input(7, PlannedRecord::default());
        if let Some((name, _)) = control_plane.direct.as_mut() {
            *name = "control-plane".to_string();
        }
        let control_plane = stored_without_flag(control_plane);
        assert_eq!(control_plane.direct_listener(), Listener::ControlPlane);
        // A private listener, by the node in its audience (a worker's).
        let private = stored_without_flag(private_input(7));
        assert_eq!(private.direct_listener(), Listener::Worker);
        // A run that recorded it keeps what it recorded.
        let mut recorded = direct_input(7, PlannedRecord::default());
        recorded.direct_on_worker = Some(false);
        assert_eq!(recorded.direct_listener(), Listener::ControlPlane);
    }

    #[test]
    fn the_token_is_never_serialized_with_the_input() {
        let input = token_input();
        let json = serde_json::to_string(&input).expect("json");
        assert!(!json.contains("secret-token"));
        let back: RunInput = serde_json::from_str(&json).expect("input");
        assert_eq!(back.token, None);
        assert_eq!(back.address, input.address);
    }

    fn serve_input() -> RunInput {
        RunInput {
            option: PlanOptionKind::TailscaleServe,
            address: "homelab.example.ts.net".into(),
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::ConfigureTailscaleServe,
                StepKind::CheckReachability,
            ]),
            new_tunnel: None,
            token: None,
            audience: Some((
                AddressAudience {
                    audience: Audience::Private,
                    private_node_id: Some(2),
                    private_via: Some("tailscale_serve".into()),
                    ..AddressAudience::default()
                },
                AddressAudience::public(),
            )),
            serve: Some(ServeTarget {
                node_id: 2,
                node_name: "homelab".into(),
                via: "tailscale_serve".into(),
                service: None,
                tailnet: Some("example.ts.net".into()),
            }),
            ..token_input()
        }
    }

    fn applied() -> ServeEntryStatus {
        ServeEntryStatus {
            entry_id: 70,
            report: Some(REPORT_APPLIED.into()),
            applied_etag: Some("\"e1\"".into()),
            ..ServeEntryStatus::default()
        }
    }

    fn serve_resource(record: &RunRecord) -> RunResource {
        record
            .created()
            .into_iter()
            .find(|r| matches!(r, RunResource::TailscaleServe { .. }))
            .expect("a Serve entry")
    }

    /// ADR 065 D4: the run declares the entry with its reference, and the
    /// step is done only once the worker's agent applied it. No DNS record
    /// and no certificate.
    #[tokio::test]
    async fn a_machine_name_run_declares_the_entry_and_waits_for_applied() {
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        assert_eq!(
            serve_resource(&record),
            RunResource::TailscaleServe {
                node_id: 2,
                node_name: "homelab".into(),
                address_id: "custom:50".into(),
                hostname: "homelab.example.ts.net".into(),
                entry_id: 70,
                created: true,
            }
        );
        let calls = ops.calls();
        assert!(
            calls.contains(&"claim_serve_entry homelab custom:50 homelab.example.ts.net".into())
        );
        assert!(!calls.iter().any(|c| c.starts_with("write_dns_record")
            || c.starts_with("challenge")
            || c.starts_with("certificate_state")));
        assert_eq!(
            ops.audience
                .lock()
                .expect("lock")
                .as_ref()
                .map(|a| a.describe()),
            Some("private to your tailnet".into())
        );
    }

    /// ADR 065 D4: the agent never overwrites a slot it did not write, so
    /// the run stops in conflict with D5's message and nothing to decide:
    /// the worker's owner frees it, then resumes.
    #[tokio::test]
    async fn a_taken_slot_stops_the_run_in_conflict_with_nothing_to_decide() {
        let ops = Fake {
            serve_status: Mutex::new(Some(ServeEntryStatus {
                entry_id: 70,
                report: Some(REPORT_CONFLICT.into()),
                detail: Some("http://127.0.0.1:3000".into()),
                ..ServeEntryStatus::default()
            })),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        assert_eq!(
            record.error.as_deref(),
            Some(
                "`homelab.example.ts.net` already serves `http://127.0.0.1:3000` (set with \
                 `tailscale serve`, not by Temps). Remove it with `tailscale serve --https=443 \
                 off`, or give this app a Service name."
            )
        );
        assert!(record.conflicts().is_empty());
        // The entry is the run's, so undo can take it back.
        assert!(matches!(
            serve_resource(&record),
            RunResource::TailscaleServe { .. }
        ));

        // Funnel on the name stops it the same way.
        let funnel = Fake {
            serve_status: Mutex::new(Some(ServeEntryStatus {
                funnel: true,
                ..applied()
            })),
            ..Default::default()
        };
        let record = execute(&serve_input(), &funnel, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        assert!(record
            .error
            .unwrap_or_default()
            .contains("Tailscale Funnel"));

        // Another setup's entry for the slot: nothing is claimed.
        let differs = Fake {
            serve_claim: Some(ServeClaim::Differs("`svc:myapp`".into())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &differs, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        assert!(!record
            .created()
            .iter()
            .any(|r| matches!(r, RunResource::TailscaleServe { .. })));

        // An agent that never answers: waiting, not failed.
        let silent = Fake {
            serve_status: Mutex::new(Some(ServeEntryStatus {
                entry_id: 70,
                worker_error: Some("Tailscale on `homelab` is `NeedsLogin`.".into()),
                ..ServeEntryStatus::default()
            })),
            ..Default::default()
        };
        let record = execute(&serve_input(), &silent, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Waiting, "{:?}", record.error);
        assert!(record.error.unwrap_or_default().contains("NeedsLogin"));
    }

    /// ADR 065 D4: undo drops the run's reference first; another setup
    /// still using the entry keeps it, and the worker is left alone.
    #[tokio::test]
    async fn undo_keeps_an_entry_another_setup_still_uses() {
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            serve_release: Some(ServeRelease::Kept(
                "homelab still serves it for another setup (set up on 3 October)".into(),
            )),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(outcome.results.iter().any(|r| r
            .label
            .starts_with("Kept homelab.example.ts.net on homelab")));
        assert!(ops
            .calls()
            .contains(&"release_serve_entry custom:50".into()));
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("forget_serve_entry")));
    }

    /// ADR 065 D4: the last reference has the agent take its handler off;
    /// undo waits for its report, then carries on with the older steps.
    #[tokio::test]
    async fn undo_waits_for_the_agent_to_remove_the_entry_then_carries_on() {
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let sink = Journaled::default();
        let outcome = undo(&mut journal, &ops, 0, &sink).await;
        let Some(Stop::Pending(why)) = &outcome.stopped else {
            panic!("expected to wait, got {:?}", outcome.stopped);
        };
        assert!(
            why.contains("homelab is taking homelab.example.ts.net off its Serve config"),
            "{why}"
        );
        // The domain this run attached is untouched while it waits.
        assert!(!ops.calls().iter().any(|c| c.starts_with("detach_domain")));
        assert!(journal.iter().any(|e| e.deleting));

        // Still removing: still waiting, saying for what.
        let again = undo(&mut journal, &ops, 0, &sink).await;
        let Some(Stop::Pending(why)) = &again.stopped else {
            panic!("expected to wait, got {:?}", again.stopped);
        };
        assert!(
            why.starts_with(
                "Waiting for homelab to take homelab.example.ts.net off its Serve config"
            ),
            "{why}"
        );

        // The agent reported `removed`: the row is gone, undo carries on.
        *ops.serve_status.lock().expect("lock") = None;
        let done = undo(&mut journal, &ops, 0, &sink).await;
        assert_eq!(done.stopped, None, "{:?}", done.results);
        assert!(ops.calls().contains(&"detach_domain 50".into()));
    }

    /// Waiting on the agent is recorded before undo stops; when it cannot
    /// be, undo says so and stops as failed, so the next undo retries.
    #[tokio::test]
    async fn undo_that_cannot_record_the_agent_is_removing_the_entry_fails() {
        struct Unsaved;
        #[async_trait]
        impl JournalSink for Unsaved {
            async fn save_journal(&self, _journal: &[JournalEntry]) -> Result<(), String> {
                Err("the database is down.".into())
            }
        }
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Unsaved).await;
        assert_eq!(
            outcome.stopped,
            Some(Stop::Failed(
                "homelab is taking homelab.example.ts.net off its Serve config, but Temps could \
                 not record that: the database is down. Undo again to carry on."
                    .into()
            ))
        );
        assert!(!ops.calls().iter().any(|c| c.starts_with("detach_domain")));
    }

    /// ADR 065 D4: something else took the slot while the entry was being
    /// removed. Temps never removes it; keeping it forgets the entry.
    #[tokio::test]
    async fn undo_never_removes_a_handler_temps_did_not_write() {
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let sink = Journaled::default();
        let _ = undo(&mut journal, &ops, 0, &sink).await;
        *ops.serve_status.lock().expect("lock") = Some(ServeEntryStatus {
            removing: true,
            report: Some(REPORT_CONFLICT.into()),
            detail: Some("`http://127.0.0.1:3000`".into()),
            ..applied()
        });
        let outcome = undo(&mut journal, &ops, 0, &sink).await;
        let Some(Stop::Conflict(why)) = &outcome.stopped else {
            panic!("expected a conflict, got {:?}", outcome.stopped);
        };
        assert!(
            why.contains("never removes Serve configuration it did not write"),
            "{why}"
        );
        let key = journal
            .iter()
            .find(|e| matches!(e.intent, Intent::TailscaleServe { .. }))
            .map(|e| e.key.clone())
            .expect("entry");
        assert!(decide(&mut journal, &key, Decision::Overwrite, true).is_err());
        decide(&mut journal, &key, Decision::Keep, true).expect("kept");
        let outcome = undo(&mut journal, &ops, 0, &sink).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(ops.calls().contains(&"forget_serve_entry 70".into()));
        assert!(ops.calls().contains(&"detach_domain 50".into()));
    }

    /// A conflict report on the last reference means the agent wrote
    /// nothing: the row goes, undo does not wait.
    #[tokio::test]
    async fn undo_of_an_entry_the_agent_never_wrote_does_not_wait() {
        let ops = Fake {
            serve_status: Mutex::new(Some(ServeEntryStatus {
                entry_id: 70,
                report: Some(REPORT_CONFLICT.into()),
                ..ServeEntryStatus::default()
            })),
            serve_release: Some(ServeRelease::Deleted),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(ops.calls().contains(&"detach_domain 50".into()));
    }

    const INSTALL: &str = "inst1";

    fn service_input() -> RunInput {
        RunInput {
            option: PlanOptionKind::TailscaleService,
            address: "myapp.example.ts.net".into(),
            steps: steps(&[
                StepKind::AttachDomain,
                StepKind::SetAudience,
                StepKind::DefineTailscaleService,
                StepKind::ConfigureTailscaleServe,
                StepKind::WaitForServiceApproval,
                StepKind::CheckReachability,
            ]),
            audience: Some((
                AddressAudience {
                    audience: Audience::Private,
                    private_node_id: Some(2),
                    private_via: Some("tailscale_service".into()),
                    private_service: Some("svc:myapp".into()),
                    ..AddressAudience::default()
                },
                AddressAudience::public(),
            )),
            serve: Some(ServeTarget {
                node_id: 2,
                node_name: "homelab".into(),
                via: "tailscale_service".into(),
                service: Some("svc:myapp".into()),
                tailnet: Some("example.ts.net".into()),
            }),
            tailscale_service: Some(ServicePlan {
                name: "svc:myapp".into(),
                tailnet: "example.ts.net".into(),
                tag: "tag:temps".into(),
                install_id: INSTALL.into(),
                seen: None,
                credential_name: String::new(),
            }),
            ..serve_input()
        }
    }

    fn homelab_entry() -> ServiceEntryHost {
        ServiceEntryHost {
            node_id: 2,
            node_name: "homelab".into(),
            address_id: "custom:50".into(),
            hostname: "myapp.example.ts.net".into(),
            tailscale_node_id: Some("nHOMELAB".into()),
            dns_name: Some("homelab.example.ts.net".into()),
            removing: false,
        }
    }

    fn host(node_id: &str, name: &str, approved: Option<bool>) -> ServiceHost {
        ServiceHost {
            node_id: Some(node_id.into()),
            name: Some(name.into()),
            approved,
        }
    }

    /// An approval level the answer left out stays unknown: the console
    /// waits instead of telling the admin to approve the worker.
    #[test]
    fn an_unknown_approval_level_is_not_read_as_not_approved() {
        let entries = [homelab_entry()];
        let approval = |approved: Option<bool>| {
            worker_approval(
                &[host("nHOMELAB", "homelab.example.ts.net", approved)],
                &entries,
                2,
                "custom:50",
            )
        };
        assert_eq!(approval(Some(true)), Some(true));
        assert_eq!(approval(Some(false)), Some(false));
        assert_eq!(approval(None), None);
        // Not a host yet, or not this worker's entry: unknown too.
        assert_eq!(worker_approval(&[], &entries, 2, "custom:50"), None);
        assert_eq!(
            worker_approval(
                &[host("nHOMELAB", "homelab.example.ts.net", Some(true))],
                &entries,
                3,
                "custom:50"
            ),
            None
        );
    }

    /// A Service run whose worker is the approved host. Its Serve entry
    /// is released at once on undo, so undo reaches the Service.
    fn approved_service() -> Fake {
        Fake {
            serve_release: Some(ServeRelease::Gone),
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            service_entries: Mutex::new(vec![homelab_entry()]),
            service_hosts: Mutex::new(vec![host("nHOMELAB", "homelab.example.ts.net", Some(true))]),
            ..Default::default()
        }
    }

    fn service_resource(record: &RunRecord) -> Option<RunResource> {
        record
            .created()
            .into_iter()
            .find(|r| matches!(r, RunResource::TailscaleService { .. }))
    }

    /// ADR 065 D4: absent at the name, the run creates the fixed
    /// definition with its marker, journals what Tailscale assigned, and
    /// is done once the admin approved the worker.
    #[tokio::test]
    async fn a_service_run_creates_it_only_when_absent_and_waits_for_approval() {
        let ops = approved_service();
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let marker = tailscale::marker(INSTALL, 0);
        assert!(ops.calls().contains(&format!("create_service {marker}")));
        match service_resource(&record) {
            Some(RunResource::TailscaleService {
                name,
                created,
                definition,
                ..
            }) => {
                assert_eq!(name, "svc:myapp");
                assert!(created);
                assert_eq!(definition.addrs, vec!["100.100.1.5".to_string()]);
                assert_eq!(definition.comment, marker);
                assert_eq!(definition.ports, vec!["tcp:443".to_string()]);
                assert_eq!(definition.tags, vec!["tag:temps".to_string()]);
            }
            other => panic!("no Service journaled: {other:?}"),
        }
        // The Serve entry names the Service, so the worker advertises it.
        assert!(ops
            .calls()
            .contains(&"claim_serve_entry homelab custom:50 myapp.example.ts.net".into()));

        // Not approved yet: waiting with the autoApprovers snippet, never
        // approving.
        let waiting = Fake {
            service_hosts: Mutex::new(vec![host("nHOMELAB", "homelab.example.ts.net", None)]),
            ..approved_service()
        };
        let record = execute(&service_input(), &waiting, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Waiting, "{:?}", record.error);
        assert_eq!(
            record.error.as_deref(),
            Some(
                temps_core::tailnet::messages::not_approved("svc:myapp", "homelab", "tag:temps")
                    .as_str()
            )
        );
    }

    /// ADR 065 D4: a Service Temps did not create is never written to:
    /// the run stops with nothing journaled for it.
    #[tokio::test]
    async fn a_foreign_service_at_the_name_is_never_written() {
        let ops = Fake {
            service: Mutex::new(Some(ServiceDefinition {
                name: "svc:myapp".into(),
                addrs: vec!["100.100.1.9".into()],
                comment: "the media server".into(),
                ports: vec!["tcp:443".into()],
                tags: vec!["tag:media".into()],
            })),
            ..approved_service()
        };
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        assert_eq!(
            record.error.as_deref(),
            Some(temps_core::tailnet::messages::service_taken("svc:myapp").as_str())
        );
        assert!(!ops.calls().iter().any(|c| c.starts_with("create_service")));
        assert!(service_resource(&record).is_none());
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("claim_serve_entry")));

        // Another install's marker is foreign too.
        let other = Fake {
            service: Mutex::new(Some(ServiceDefinition::fixed(
                "svc:myapp",
                "tag:temps",
                &tailscale::marker("another-install", 4),
            ))),
            ..approved_service()
        };
        let record = execute(&service_input(), &other, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        assert!(!other
            .calls()
            .iter()
            .any(|c| c.starts_with("create_service")));
    }

    /// ADR 065 D4: a host no Serve entry accounts for is never accepted.
    #[tokio::test]
    async fn an_unrecorded_host_stops_the_run() {
        let ops = Fake {
            service_hosts: Mutex::new(vec![
                host("nHOMELAB", "homelab.example.ts.net", Some(true)),
                host("nNAS", "nas.example.ts.net", Some(true)),
            ]),
            ..approved_service()
        };
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Conflict);
        let error = record.error.unwrap_or_default();
        assert!(error.contains("`nas`"), "{error}");
        assert!(!error.contains("`homelab`"), "{error}");
    }

    /// A Service deleted after the define step is not recreated behind
    /// the user's back: the run stops so undo can take it apart.
    #[tokio::test]
    async fn a_service_deleted_after_it_was_defined_fails_the_run() {
        let ops = Fake {
            // The define step reads twice (absent, then the created one).
            vanish_after: Some(2),
            ..approved_service()
        };
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed, "{:?}", record.error);
        assert!(record.error.unwrap_or_default().contains("is gone"));
        assert_eq!(
            ops.calls()
                .iter()
                .filter(|c| c.starts_with("create_service"))
                .count(),
            1
        );
    }

    /// ADR 065 D4: a Service whose marker is no longer this run's (someone
    /// deleted Temps' and made their own at the name) is kept, and undo
    /// never offers to delete it, even with this run's creation journal.
    #[tokio::test]
    async fn undo_never_offers_to_delete_a_service_that_lost_this_runs_marker() {
        let ops = approved_service();
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let created = ops.service.lock().expect("lock").clone().expect("created");
        for (case, comment) in [
            ("a foreign comment", "the media server".to_string()),
            ("no marker", String::new()),
            (
                "another run of this install",
                tailscale::marker(INSTALL, 99),
            ),
            ("another install", tailscale::marker("another-install", 0)),
        ] {
            let replaced = ServiceDefinition {
                comment: comment.clone(),
                ..created.clone()
            };
            let ops = Fake {
                creation: Some((created.clone(), chrono::Utc::now())),
                service: Mutex::new(Some(replaced)),
                serve_release: Some(ServeRelease::Gone),
                reachable: true,
                serve_status: Mutex::new(Some(applied())),
                ..Default::default()
            };
            let mut journal = record.journal.clone();
            let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
            assert_eq!(outcome.stopped, None, "{case}: {:?}", outcome);
            assert!(
                outcome
                    .results
                    .iter()
                    .any(|r| r.label.starts_with("Kept `svc:myapp`: `svc:myapp`")
                        && r.label.contains("not Temps' to delete")),
                "{case}: {:?}",
                outcome.results
            );
            assert!(
                !ops.calls().iter().any(|c| c.starts_with("delete_service")),
                "{case}"
            );
            assert!(
                journal.iter().all(|e| e.shown_service.is_none()),
                "{case}: nothing is shown to confirm"
            );
        }
    }

    #[tokio::test]
    async fn a_pending_serve_entry_is_found_by_this_runs_reference() {
        let intent = Intent::TailscaleServe {
            node_id: 3,
            node_name: "worker-1".into(),
            address_id: "custom:9".into(),
            hostname: "myapp.example.com".into(),
            service: None,
        };
        let ops = Fake::default();
        assert_eq!(look(&ops, 7, &intent).await, Ok(Found::Missing));
        *ops.serve_ref.lock().expect("lock") = Some((21, true));
        assert_eq!(
            look(&ops, 7, &intent).await,
            Ok(Found::Made(Box::new(RunResource::TailscaleServe {
                node_id: 3,
                node_name: "worker-1".into(),
                address_id: "custom:9".into(),
                hostname: "myapp.example.com".into(),
                entry_id: 21,
                created: true,
            })))
        );
    }

    #[tokio::test]
    async fn a_pending_oauth_client_save_is_found_by_its_name() {
        let intent = Intent::TailscaleCredential {
            name: "Tailscale example.ts.net".into(),
        };
        let ops = Fake::default();
        assert_eq!(look(&ops, 7, &intent).await, Ok(Found::Missing));
        let saved = RunResource::TailscaleCredential {
            id: 12,
            name: "Tailscale example.ts.net".into(),
        };
        ops.found
            .lock()
            .expect("lock")
            .push((intent.key(0), saved.clone()));
        assert_eq!(
            look(&ops, 7, &intent).await,
            Ok(Found::Made(Box::new(saved)))
        );
    }

    #[tokio::test]
    async fn a_pending_service_create_is_this_runs_only_with_its_own_marker() {
        let marker = tailscale::marker(INSTALL, 7);
        let intent = Intent::TailscaleService {
            tailnet: "example.ts.net".into(),
            name: "svc:myapp".into(),
            marker: marker.clone(),
        };
        let ops = Fake::default();
        assert_eq!(look(&ops, 7, &intent).await, Ok(Found::Missing));

        let ours = ServiceDefinition::fixed("svc:myapp", "tag:temps", &marker);
        *ops.service.lock().expect("lock") = Some(ours.clone());
        match look(&ops, 7, &intent).await {
            Ok(Found::Made(resource)) => assert_eq!(
                *resource,
                RunResource::TailscaleService {
                    tailnet: "example.ts.net".into(),
                    name: "svc:myapp".into(),
                    created: true,
                    creator_run_id: 7,
                    definition: ours,
                }
            ),
            other => panic!("expected the run's own Service, got {other:?}"),
        }

        // Another run's marker, even of this install, is not this run's.
        let theirs =
            ServiceDefinition::fixed("svc:myapp", "tag:temps", &tailscale::marker(INSTALL, 8));
        *ops.service.lock().expect("lock") = Some(theirs);
        assert!(matches!(
            look(&ops, 7, &intent).await,
            Ok(Found::Changed(what)) if what.contains("which this run did not write")
        ));
    }

    #[test]
    fn only_this_runs_own_marker_is_temps_to_delete() {
        let ours =
            ServiceDefinition::fixed("svc:myapp", "tag:temps", &tailscale::marker(INSTALL, 7));
        assert!(still_ours(&ours, "svc:myapp", INSTALL, 7).is_ok());
        assert!(still_ours(&ours, "svc:myapp", INSTALL, 8).is_err());
        assert!(still_ours(&ours, "svc:myapp", "another-install", 7).is_err());
        // An unknown install owns nothing.
        assert!(still_ours(&ours, "svc:myapp", "", 7).is_err());
        let unmarked = ServiceDefinition {
            comment: String::new(),
            ..ours.clone()
        };
        assert!(still_ours(&unmarked, "svc:myapp", INSTALL, 7)
            .unwrap_err()
            .contains("no longer carries the marker"));
    }

    /// ADR 065 D4: undo keeps a Service any Serve entry still names, and
    /// never deletes one no journal of this install records creating.
    #[tokio::test]
    async fn undo_keeps_a_service_in_use_or_without_its_creation_journal() {
        let ops = approved_service();
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);

        // Still in use.
        let mut journal = record.journal.clone();
        *ops.service_entries.lock().expect("lock") = vec![ServiceEntryHost {
            node_name: "nas".into(),
            hostname: "myapp.example.ts.net".into(),
            ..homelab_entry()
        }];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(outcome
            .results
            .iter()
            .any(|r| r.label == "Kept `svc:myapp`: it still serves myapp.example.ts.net on nas"));
        assert!(!ops.calls().iter().any(|c| c.starts_with("delete_service")));

        // Nothing uses it, but no journal records creating it.
        let mut journal = record.journal.clone();
        ops.service_entries.lock().expect("lock").clear();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(outcome
            .results
            .iter()
            .any(|r| r.label
                == "Kept `svc:myapp`: no setup of this Temps install records creating it"));
        assert!(!ops.calls().iter().any(|c| c.starts_with("delete_service")));
    }

    /// ADR 065 D4: undo never deletes a Service on its own. It asks; a
    /// confirmed delete names what the user was shown, and a check that no
    /// longer holds under the lock keeps it. Going forward there is
    /// nothing to decide.
    #[tokio::test]
    async fn undo_deletes_a_service_only_once_a_person_confirms_it() {
        let ops = approved_service();
        let record = execute(&service_input(), &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let shown = ops.service.lock().expect("lock").clone().expect("created");
        ops.service_entries.lock().expect("lock").clear();
        ops.service_hosts.lock().expect("lock").clear();
        let ops = Fake {
            creation: Some((shown.clone(), chrono::Utc::now())),
            service: Mutex::new(Some(shown.clone())),
            serve_release: Some(ServeRelease::Gone),
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            ..Default::default()
        };

        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        let Some(Stop::Conflict(question)) = outcome.stopped else {
            panic!("undo did not ask: {:?}", outcome);
        };
        assert!(
            question.starts_with(
                "Delete `svc:myapp` from tailnet `example.ts.net`? It was created by this \
                 Temps install on"
            ),
            "{question}"
        );
        assert!(!ops.calls().iter().any(|c| c.starts_with("delete_service")));
        let key = journal
            .iter()
            .find(|e| matches!(e.intent, Intent::TailscaleService { .. }))
            .map(|e| e.key.clone())
            .expect("the Service's entry");
        assert_eq!(
            journal
                .iter()
                .find(|e| e.key == key)
                .and_then(|e| e.shown_service.clone()),
            Some(shown.clone())
        );

        // Going forward is refused: Temps never changes a Service.
        let mut forward = journal.clone();
        assert!(decide(&mut forward, &key, Decision::Overwrite, false)
            .unwrap_err()
            .contains("never changes a Tailscale Service"));

        // Confirmed: deleted, naming what was shown.
        let mut confirmed = journal.clone();
        decide(&mut confirmed, &key, Decision::Overwrite, true).expect("decide");
        let outcome = undo(&mut confirmed, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(ops.calls().contains(&format!(
            "delete_service example.ts.net svc:myapp {}",
            shown.comment
        )));
        assert!(outcome
            .results
            .iter()
            .any(|r| r.label == "Deleted `svc:myapp` from example.ts.net"));

        // A check that no longer holds under the lock keeps it.
        let reused = Fake {
            deletion: Some(ServiceDeletion::Kept(
                "`svc:myapp` is used again, by `myapp` on `nas`".into(),
            )),
            serve_release: Some(ServeRelease::Gone),
            ..Default::default()
        };
        let mut confirmed = journal.clone();
        decide(&mut confirmed, &key, Decision::Overwrite, true).expect("decide");
        let outcome = undo(&mut confirmed, &reused, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(
            outcome
                .results
                .iter()
                .any(|r| r.label
                    == "Kept `svc:myapp`: `svc:myapp` is used again, by `myapp` on `nas`")
        );

        // Declined: kept, nothing deleted.
        let declined = Fake::default();
        let mut kept = journal.clone();
        decide(&mut kept, &key, Decision::Keep, true).expect("decide");
        let outcome = undo(&mut kept, &declined, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(!declined
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_service")));
    }

    /// A reported install: the console's hostname resolved to Cloudflare,
    /// and a run pointed the app's record at that edge. A run never writes
    /// a known proxy's address as an origin, whatever its plan held.
    #[tokio::test]
    async fn a_run_never_points_a_record_at_a_cloudflare_address() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let input = RunInput {
            direct: Some(("control-plane".into(), "104.16.0.1".parse().expect("ip"))),
            ..direct_input(9, PlannedRecord::Absent)
        };
        let after = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(after.state, RunState::Failed);
        let error = after.error.expect("error");
        assert!(error.contains("Cloudflare"), "{error}");
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));

        let manual = RunInput {
            option: PlanOptionKind::DirectManualDns,
            steps: steps(&[StepKind::ShowDnsRecord]),
            ..input
        };
        let after = execute(&manual, &Fake::default(), &Saved::default(), timing()).await;
        assert_eq!(after.state, RunState::Failed);
        assert!(after.error.expect("error").contains("Cloudflare"));
    }

    /// ADR 031: the direct way in through a managed zone takes the zone's
    /// proxy default; a private listener's record is always DNS only.
    #[tokio::test]
    async fn the_record_takes_the_zones_proxy_default_only_for_a_direct_way_in() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        execute(
            &direct_input(9, PlannedRecord::Absent),
            &ops,
            &Saved::default(),
            timing(),
        )
        .await;
        assert!(ops.calls().contains(&"dns_record_proxied None".to_string()));

        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let private = RunInput {
            option: PlanOptionKind::PrivateWorker,
            ..direct_input(9, PlannedRecord::Absent)
        };
        execute(&private, &ops, &Saved::default(), timing()).await;
        assert!(ops
            .calls()
            .contains(&"dns_record_proxied Some(false)".to_string()));
    }

    /// A DNS-only record already at the right address, in a zone that
    /// proxies by default: the run turns the proxy on rather than skip it,
    /// journals the change, and undo puts the record back DNS only.
    #[tokio::test]
    async fn a_proxy_only_difference_is_written_and_undone() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let at_ingress = record("203.0.113.5", None, "before");
        *ops.dns.lock().expect("lock") = Some(at_ingress.clone());
        let input = RunInput {
            dns_proxied: Some(true),
            ..direct_input(
                9,
                PlannedRecord::Present {
                    record: at_ingress.clone(),
                },
            )
        };
        let done_run = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(done_run.state, RunState::Succeeded);
        assert!(ops
            .calls()
            .contains(&"dns_record_proxied Some(true)".to_string()));
        let change = done_run
            .journal
            .iter()
            .find(|e| matches!(e.intent, Intent::DnsChange { .. }))
            .expect("the proxy-only change is journaled");
        let Intent::DnsChange { before, .. } = &change.intent else {
            unreachable!()
        };
        assert_eq!(before.proxied, Some(false));

        let mut journal = done_run.journal.clone();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        let calls = ops.calls();
        let restore = calls
            .iter()
            .rposition(|c| c == "write_dns_record 203.0.113.5 None")
            .expect("undo rewrites the record");
        assert_eq!(calls[restore + 1], "dns_record_proxied Some(false)");

        // Same address and the same flag: nothing to do.
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let proxied = DnsRecordState {
            proxied: Some(true),
            ..at_ingress
        };
        *ops.dns.lock().expect("lock") = Some(proxied.clone());
        let input = RunInput {
            dns_proxied: Some(true),
            ..direct_input(9, PlannedRecord::Present { record: proxied })
        };
        execute(&input, &ops, &Saved::default(), timing()).await;
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("write_dns_record")));
    }

    /// A reported install: the run's record was proxied by hand at
    /// Cloudflare afterwards, which left its marker stale, and undo refused
    /// to remove it. A change of the proxy flag alone keeps it this run's.
    #[tokio::test]
    async fn undo_removes_a_record_whose_proxy_was_switched_since() {
        let ops = Fake::default();
        *ops.dns.lock().expect("lock") = Some(DnsRecordState {
            managed: false,
            run_id: None,
            proxied: Some(true),
            proxy_toggled_run_id: Some(9),
            ..record("203.0.113.5", None, "later")
        });
        let mut journal = vec![created_record("203.0.113.5")];
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        let calls = ops.calls();
        let reclaimed = calls
            .iter()
            .position(|c| c == "reclaim_dns_record myapp.example.com A 9")
            .expect("reclaimed");
        let removed = calls
            .iter()
            .position(|c| c == "remove_dns_record myapp.example.com myapp A")
            .expect("removed");
        assert!(reclaimed < removed, "{calls:?}");
        assert_eq!(journal[0].state, JournalState::Absent);

        // Another run's toggled record, or other content: never taken back.
        for state in [
            DnsRecordState {
                managed: false,
                proxy_toggled_run_id: Some(3),
                ..record("203.0.113.5", None, "later")
            },
            DnsRecordState {
                managed: false,
                proxy_toggled_run_id: Some(9),
                ..record("192.0.2.44", None, "later")
            },
        ] {
            let ops = Fake::default();
            *ops.dns.lock().expect("lock") = Some(state);
            let mut journal = vec![created_record("203.0.113.5")];
            let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
            assert!(matches!(outcome.stopped, Some(Stop::Conflict(_))));
            assert!(
                !ops.calls()
                    .iter()
                    .any(|c| c.starts_with("reclaim_dns_record")
                        || c.starts_with("remove_dns_record"))
            );
        }
    }

    /// Taking the record back failing stops undo before it removes
    /// anything older, like any read that fails.
    #[tokio::test]
    async fn undo_stops_when_a_proxy_switched_record_cannot_be_taken_back() {
        let ops = Fake {
            fail: vec!["reclaim_dns_record"],
            ..Default::default()
        };
        *ops.dns.lock().expect("lock") = Some(DnsRecordState {
            managed: false,
            proxy_toggled_run_id: Some(9),
            ..record("203.0.113.5", None, "later")
        });
        let mut journal = vec![created_record("203.0.113.5")];
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        let Some(Stop::Failed(why)) = &outcome.stopped else {
            panic!("expected a failure, got {:?}", outcome.stopped);
        };
        assert!(why.contains("could not take it back"), "{why}");
        assert!(!ops
            .calls()
            .iter()
            .any(|c| c.starts_with("remove_dns_record")));
    }

    /// Undo of a changed record puts back its proxy flag with its content.
    #[tokio::test]
    async fn undo_restores_the_proxy_flag_the_record_had() {
        let ops = Fake {
            reachable: true,
            ..Default::default()
        };
        let before = DnsRecordState {
            proxied: Some(true),
            ..was()
        };
        *ops.dns.lock().expect("lock") = Some(before.clone());
        let input = direct_input(9, PlannedRecord::Present { record: before });
        let done_run = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(done_run.state, RunState::Succeeded);
        let mut journal = done_run.journal.clone();
        let outcome = undo(&mut journal, &ops, 9, &Journaled::default()).await;
        assert!(outcome.stopped.is_none(), "{:?}", outcome.stopped);
        assert!(ops
            .calls()
            .contains(&"dns_record_proxied Some(true)".to_string()));
    }

    /// What a source file says once comments and the contents of string
    /// literals are blanked (same length, so offsets carry over), and each
    /// string literal's offset and text.
    fn code_and_strings(source: &str) -> (String, Vec<(usize, String)>) {
        let bytes = source.as_bytes();
        let mut code = bytes.to_vec();
        let mut strings = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'/' if bytes.get(i + 1) == Some(&b'/') => {
                    while i < bytes.len() && bytes[i] != b'\n' {
                        code[i] = b' ';
                        i += 1;
                    }
                }
                b'/' if bytes.get(i + 1) == Some(&b'*') => {
                    while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                        code[i] = b' ';
                        i += 1;
                    }
                    code[i..(i + 2).min(bytes.len())].fill(b' ');
                    i += 2;
                }
                b'"' => {
                    let start = i;
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' {
                        if bytes[i] == b'\\' {
                            code[i] = b' ';
                            i += 1;
                        }
                        code[i] = b' ';
                        i += 1;
                    }
                    strings.push((start, source[start + 1..i].to_string()));
                    i += 1;
                }
                // A char literal; otherwise a lifetime.
                b'\'' if bytes.get(i + 1) == Some(&b'\\') => {
                    let mut end = i + 2;
                    while end < bytes.len() && bytes[end] != b'\'' {
                        end += 1;
                    }
                    code[i..=end.min(bytes.len() - 1)].fill(b' ');
                    i = end + 1;
                }
                b'\'' if bytes.get(i + 2) == Some(&b'\'') => {
                    code[i..i + 3].fill(b' ');
                    i += 3;
                }
                _ => i += 1,
            }
        }
        (
            String::from_utf8(code).expect("blanking keeps UTF-8"),
            strings,
        )
    }

    /// The byte spans of the argument lists of every call to `callee`.
    fn call_spans(code: &str, callee: &str) -> Vec<(usize, usize)> {
        let bytes = code.as_bytes();
        code.match_indices(callee)
            .map(|(at, _)| {
                let open = at + callee.len() - 1;
                let mut depth = 0usize;
                let mut end = open;
                for (offset, byte) in bytes[open..].iter().enumerate() {
                    match byte {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                end = open + offset;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                (open, end)
            })
            .collect()
    }

    /// Labels in `source` that say a resource was left in place but are not
    /// built with [`UndoResult::kept`] (or the provider's `UndoCheck::Left`,
    /// which undo turns into one): each would show the resource as removed.
    fn kept_labels_without_a_reason(source: &str) -> Vec<String> {
        let (code, strings) = code_and_strings(source);
        let spans: Vec<(usize, usize)> = ["UndoResult::kept(", "UndoCheck::Left("]
            .iter()
            .flat_map(|callee| call_spans(&code, callee))
            .collect();
        strings
            .into_iter()
            .filter(|(_, text)| crate::reachability::model::label_says_kept(text))
            .filter(|(at, _)| !spans.iter().any(|(open, end)| open < at && at < end))
            .map(|(_, text)| text)
            .collect()
    }

    /// Every undo branch that leaves a resource in place on purpose says
    /// why in `kept`: a label alone ("Kept …", "Left …") is never enough,
    /// since the run, the console and the audit count a result without
    /// `kept` as removed. Scans the engine's undo and every provider's.
    #[test]
    fn every_undo_result_that_keeps_something_says_why() {
        // The scan itself catches a label-only keep.
        assert_eq!(
            kept_labels_without_a_reason(
                r#"results.push(UndoResult::done(resource.clone(), format!("Kept {x}: {why}")));
                   results.push(UndoResult::kept(resource, format!("Left {x}"), why));"#
            ),
            vec!["Kept {x}: {why}".to_string()]
        );
        let engine = include_str!("run.rs");
        let engine = &engine[engine
            .find("pub async fn undo(")
            .expect("the engine's undo")
            ..engine.find("\n#[cfg(test)]").expect("its tests")];
        for (file, source) in [
            ("reachability/run.rs", engine),
            (
                "providers/tailscale/run.rs",
                include_str!("../providers/tailscale/run.rs"),
            ),
            (
                "providers/cloudflare/run.rs",
                include_str!("../providers/cloudflare/run.rs"),
            ),
        ] {
            assert!(
                source.contains("UndoResult::kept(") || source.contains("UndoCheck::Left("),
                "{file}: nothing to scan"
            );
            assert_eq!(
                kept_labels_without_a_reason(source),
                Vec::<String>::new(),
                "{file}: an undo result says it kept something without saying why; build it \
                 with UndoResult::kept"
            );
        }
    }

    /// A Serve entry another setup still uses and an OAuth client a
    /// Service setup still needs are kept on purpose: settled, with why.
    #[tokio::test]
    async fn undo_says_why_it_kept_a_serve_entry_or_oauth_client_still_in_use() {
        let why = "homelab still serves it for another setup (set up on 3 October)";
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            serve_release: Some(ServeRelease::Kept(why.into())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        let serve = outcome
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::TailscaleServe { .. }))
            .expect("the Serve entry's result");
        assert!(serve.ok, "{serve:?}");
        assert_eq!(serve.kept.as_deref(), Some(why), "{serve:?}");

        let needed = "the Service setup for svc:myapp still uses it";
        let ops = Fake {
            credential_kept: Some(needed.into()),
            ..Default::default()
        };
        let client = RunResource::TailscaleCredential {
            id: 12,
            name: "Tailscale example.ts.net".into(),
        };
        let mut journal = vec![done(
            Intent::TailscaleCredential {
                name: "Tailscale example.ts.net".into(),
            },
            client.clone(),
        )];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(outcome.results.len(), 1, "{:?}", outcome.results);
        assert_eq!(outcome.results[0].resource, client);
        assert!(outcome.results[0].ok);
        assert_eq!(outcome.results[0].kept.as_deref(), Some(needed));
    }

    fn http_policy_entry(hostname: &str) -> JournalEntry {
        done(
            Intent::HttpPolicy {
                hostname: hostname.into(),
                before: Some(HttpPolicy::AllowAll),
                after: HttpPolicy::HttpsOnly,
            },
            RunResource::HttpPolicy {
                hostname: hostname.into(),
                before: Some(HttpPolicy::AllowAll),
                after: HttpPolicy::HttpsOnly,
            },
        )
    }

    /// ADR 070 D2: a choice made again after the run stays, and the result
    /// says why, so it is never counted as put back.
    #[tokio::test]
    async fn undo_says_why_it_left_a_choice_made_again_after_the_run() {
        let ops = Fake {
            http_policy: Mutex::new(Some(HttpPolicy::AllowHttp)),
            ..Default::default()
        };
        let mut journal = vec![http_policy_entry("myapp.example.com")];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(outcome.results.len(), 1, "{:?}", outcome.results);
        assert!(outcome.results[0].ok);
        assert_eq!(
            outcome.results[0].kept.as_deref(),
            Some("it was chosen again after this run")
        );
        assert_eq!(
            *ops.http_policy.lock().expect("lock"),
            Some(HttpPolicy::AllowHttp)
        );
    }

    /// The HTTP choice and audience of an address the run attached go with
    /// the address: reported as undone only once it is detached, and as not
    /// undone, still to retry, when detaching it fails.
    #[tokio::test]
    async fn an_attached_address_choices_are_settled_only_with_its_detach() {
        let journal = || {
            vec![
                done(
                    Intent::CustomDomain {
                        domain: "myapp.example.com".into(),
                        environment_id: 7,
                    },
                    RunResource::CustomDomain {
                        id: 50,
                        domain: "myapp.example.com".into(),
                    },
                ),
                http_policy_entry("myapp.example.com"),
                done(
                    Intent::AddressAudience {
                        hostname: "myapp.example.com".into(),
                        before: AddressAudience::public(),
                        after: AddressAudience::signed_in(temps_core::gate::GateKind::Temps, None),
                    },
                    RunResource::AddressAudience {
                        hostname: "myapp.example.com".into(),
                        before: AddressAudience::public(),
                        after: AddressAudience::signed_in(temps_core::gate::GateKind::Temps, None),
                    },
                ),
            ]
        };

        let detached = Fake::default();
        let mut entries = journal();
        let outcome = undo(&mut entries, &detached, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        let order: Vec<&str> = outcome
            .results
            .iter()
            .map(|r| match r.resource {
                RunResource::CustomDomain { .. } => "address",
                RunResource::HttpPolicy { .. } => "policy",
                RunResource::AddressAudience { .. } => "audience",
                _ => "other",
            })
            .collect();
        assert_eq!(order[0], "address", "{:?}", outcome.results);
        assert_eq!(order.len(), 3, "{:?}", outcome.results);
        assert!(outcome
            .results
            .iter()
            .all(|r| r.ok && r.kept.is_none() && !label_says_kept(&r.label)));
        assert!(entries.iter().all(|e| e.state == JournalState::Absent));

        let stuck = Fake {
            fail: vec!["detach_domain"],
            ..Default::default()
        };
        let mut entries = journal();
        let outcome = undo(&mut entries, &stuck, 0, &Journaled::default()).await;
        assert_eq!(outcome.results.len(), 3, "{:?}", outcome.results);
        assert!(
            outcome.results.iter().all(|r| !r.ok),
            "{:?}",
            outcome.results
        );
        assert!(
            entries.iter().all(|e| e.state == JournalState::Done),
            "{entries:?}"
        );
        assert!(outcome.results[1]
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("database is down"));
    }

    /// Undo that stops on a failure names the resource it stopped at among
    /// its results, with why, so the audit's `failed` list carries it.
    #[tokio::test]
    async fn undo_names_the_resource_it_stopped_at_when_it_fails() {
        let ops = Fake {
            fail: vec!["read_dns_record"],
            ..Default::default()
        };
        let mut journal = vec![created_record("203.0.113.5")];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        let Some(Stop::Failed(why)) = &outcome.stopped else {
            panic!("expected a failed stop, got {:?}", outcome.stopped);
        };
        assert_eq!(outcome.results.len(), 1, "{:?}", outcome.results);
        let failed = &outcome.results[0];
        assert!(matches!(failed.resource, RunResource::DnsRecord { .. }));
        assert!(!failed.ok);
        assert_eq!(failed.error.as_deref(), Some(why.as_str()));
        assert_eq!(journal[0].state, JournalState::Done);
    }

    /// An address the run attached, with the HTTP choice and audience it set
    /// on it.
    fn attached_with_choices() -> Vec<JournalEntry> {
        vec![
            done(
                Intent::CustomDomain {
                    domain: "myapp.example.com".into(),
                    environment_id: 7,
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into(),
                },
            ),
            http_policy_entry("myapp.example.com"),
            done(
                Intent::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: AddressAudience::public(),
                    after: AddressAudience::signed_in(temps_core::gate::GateKind::Temps, None),
                },
                RunResource::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: AddressAudience::public(),
                    after: AddressAudience::signed_in(temps_core::gate::GateKind::Temps, None),
                },
            ),
        ]
    }

    /// An address moved to another project since the run attached it is
    /// no longer the run's: kept, with why, and so are the choices on it;
    /// none of them is reported removed.
    #[tokio::test]
    async fn undo_keeps_an_address_that_moved_away_with_its_choices() {
        let ops = Fake {
            detach: Some(DomainDetach::Moved),
            ..Default::default()
        };
        let mut journal = attached_with_choices();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(outcome.results.len(), 3, "{:?}", outcome.results);
        assert!(
            outcome
                .results
                .iter()
                .all(|r| r.ok && r.kept.as_deref() == Some(ADDRESS_MOVED)),
            "{:?}",
            outcome.results
        );
        assert!(journal.iter().all(|e| e.state == JournalState::Kept));
    }

    /// The journal of a setup that connected DNS, attached the address,
    /// wrote its record and got its certificate, oldest first.
    fn direct_managed_journal() -> Vec<JournalEntry> {
        let host = || "myapp.example.com".to_string();
        vec![
            done(
                Intent::DnsProvider {
                    name: "Cloudflare".into(),
                },
                RunResource::DnsProvider {
                    id: 3,
                    name: "Cloudflare".into(),
                },
            ),
            done(
                Intent::ManagedDomain {
                    provider_id: 3,
                    domain: "example.com".into(),
                },
                RunResource::ManagedDomain {
                    provider_id: 3,
                    domain: "example.com".into(),
                },
            ),
            done(
                Intent::CustomDomain {
                    domain: host(),
                    environment_id: 7,
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: host(),
                },
            ),
            done(
                Intent::DnsRecord {
                    hostname: host(),
                    label: "myapp".into(),
                    record_type: "A".into(),
                },
                RunResource::DnsRecord {
                    hostname: host(),
                    label: "myapp".into(),
                    record_type: "A".into(),
                    content: Some("203.0.113.5".into()),
                },
            ),
            done(
                Intent::Certificate { domain: host() },
                RunResource::Certificate {
                    domain: host(),
                    domain_id: Some(FAKE_CERTIFICATE_ROW),
                },
            ),
        ]
    }

    /// An address that moved away answers through its certificate and DNS
    /// record, and its DNS is managed through the provider the run
    /// connected: undoing the run removes none of them, on a retry either.
    #[tokio::test]
    async fn undo_keeps_what_an_address_that_moved_away_answers_through() {
        let ops = Fake {
            detach: Some(DomainDetach::Moved),
            not_ours: Some(NotOurs::Moved),
            ..Default::default()
        };
        let mut journal = direct_managed_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(outcome.results.len(), 5, "{:?}", outcome.results);
        assert!(
            outcome.results.iter().all(|r| r.ok && r.kept.is_some()),
            "{:?}",
            outcome.results
        );
        assert!(journal.iter().all(|e| e.state == JournalState::Kept));
        assert!(
            ops.calls()
                .iter()
                .all(|c| !c.starts_with("delete_") && !c.starts_with("remove_")),
            "{:?}",
            ops.calls()
        );

        // Interrupted after the newest entries were settled: the provider is
        // still asked about on its own.
        let mut resumed = direct_managed_journal();
        for entry in &mut resumed[2..] {
            entry.state = JournalState::Kept;
        }
        let outcome = undo(&mut resumed, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(resumed.iter().all(|e| e.state == JournalState::Kept));
    }

    /// Its tunnel choice and the edge rules in front of it stay as well:
    /// taking a rule off would open another project's address.
    #[tokio::test]
    async fn undo_keeps_the_tunnel_choice_and_edge_rules_of_an_address_that_moved_away() {
        let ops = Fake {
            not_ours: Some(NotOurs::Moved),
            ..Default::default()
        };
        let host = || "myapp.example.com".to_string();
        let mut journal = vec![
            done(
                Intent::HostnameChoice {
                    hostname: host(),
                    connector_id: 9,
                    previous: PreviousChoice::Automatic,
                },
                RunResource::HostnameChoice {
                    hostname: host(),
                    connector_id: 9,
                    previous: PreviousChoice::Automatic,
                },
            ),
            done(
                Intent::EdgeRule {
                    hostname: host(),
                    purpose: EdgeRulePurpose::HttpsRedirect,
                    connector_id: Some(9),
                },
                RunResource::EdgeRule {
                    hostname: host(),
                    purpose: EdgeRulePurpose::HttpsRedirect,
                    provider_id: 3,
                    zone: "example.com".into(),
                    zone_id: "zone-1".into(),
                    ruleset_id: "ruleset-1".into(),
                    rule_id: "rule-1".into(),
                    expression: "http.host eq \"myapp.example.com\"".into(),
                },
            ),
        ];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(journal.iter().all(|e| e.state == JournalState::Kept));
        assert!(
            outcome
                .results
                .iter()
                .all(|r| r.ok && r.kept.as_deref() == Some(NotOurs::Moved.why())),
            "{:?}",
            outcome.results
        );
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    }

    /// An address another setup's Serve entry keeps is served with its
    /// certificate, so that stays with it.
    #[tokio::test]
    async fn undo_keeps_the_certificate_of_an_address_another_setup_serves() {
        let host = "myapp.example.com";
        let why = "homelab still serves it for another setup";
        let ops = Fake {
            serve_release: Some(ServeRelease::Kept(why.into())),
            serve_shared: true,
            ..Default::default()
        };
        let mut journal = direct_managed_journal().split_off(2);
        journal.remove(1);
        journal.push(served_on_worker_2(host));
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(journal[0].state, JournalState::Kept);
        assert_eq!(journal[1].state, JournalState::Kept);
        assert!(
            !ops.calls()
                .iter()
                .any(|c| c.starts_with("delete_certificate") || c.starts_with("detach_domain")),
            "{:?}",
            ops.calls()
        );
    }

    /// The same setup, its address still its own: all of the address goes.
    #[tokio::test]
    async fn undo_removes_what_its_own_address_answered_through() {
        let ops = Fake {
            dns: Mutex::new(None),
            ..Default::default()
        };
        let mut journal = direct_managed_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert!(
            outcome.results.iter().all(|r| r.ok),
            "{:?}",
            outcome.results
        );
        // The account and its zone, the oldest two, are for a person to
        // remove.
        let states: Vec<JournalState> = journal.iter().map(|e| e.state).collect();
        assert_eq!(states[..2], [JournalState::Kept; 2]);
        assert_eq!(states[2..], [JournalState::Absent; 3]);
        assert!(ops
            .calls()
            .iter()
            .any(|c| c.starts_with("delete_certificate")));
    }

    /// An address that changes hands between two steps of an undo keeps what
    /// was not undone yet.
    #[tokio::test]
    async fn undo_asks_again_whose_the_address_is_at_every_step() {
        let ops = Fake {
            detach: Some(DomainDetach::Moved),
            next_not_ours: Mutex::new(vec![None]),
            not_ours: Some(NotOurs::Moved),
            ..Default::default()
        };
        let mut journal = direct_managed_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        let states: Vec<JournalState> = journal.iter().map(|e| e.state).collect();
        // The certificate, undone first, was still the run's.
        assert_eq!(states[4], JournalState::Absent, "{:?}", outcome.results);
        assert!(
            states[..4].iter().all(|s| *s == JournalState::Kept),
            "{:?}",
            outcome.results
        );
    }

    /// The DNS account a run connected, a zone it added and one it let Temps
    /// manage stay, whatever became of the rest: anything may rely on them by
    /// then. The reason says where to remove them, and names nothing that
    /// uses them.
    #[tokio::test]
    async fn undo_leaves_the_dns_account_and_its_zones_for_a_person_to_remove() {
        let turned_on = done(
            Intent::AutoManageEnabled {
                provider_id: 4,
                domain: "other.example".into(),
            },
            RunResource::AutoManageEnabled {
                provider_id: 4,
                domain: "other.example".into(),
            },
        );
        for pending in [false, true] {
            let ops = Fake::default();
            let mut journal = direct_managed_journal();
            journal.insert(0, turned_on.clone());
            if pending {
                // Interrupted before what the run made was recorded.
                for entry in &mut journal[..3] {
                    let resource = entry.resource.take().expect("resource");
                    ops.exists(&entry.intent, resource);
                    entry.state = JournalState::Pending;
                }
            }
            let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
            assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
            let states: Vec<JournalState> = journal.iter().map(|e| e.state).collect();
            assert_eq!(states[..3], [JournalState::Kept; 3], "{pending}");
            assert_eq!(states[3..], [JournalState::Absent; 3], "{pending}");
            assert!(
                !ops.calls().contains(&"set_auto_manage false".to_string()),
                "{:?}",
                ops.calls()
            );
            let kept: Vec<&str> = outcome
                .results
                .iter()
                .filter_map(|r| r.kept.as_deref())
                .collect();
            assert_eq!(kept.len(), 3, "{:?}", outcome.results);
            assert!(
                kept.iter().all(|why| why.contains("under DNS providers")),
                "{kept:?}"
            );
        }
    }

    /// Who an address is for, and what it answers besides HTTPS, are the
    /// custom domain's: another one under the name keeps its own, whatever
    /// was decided about the run's. A route that shares the name has neither,
    /// so the run's address gets back what it had.
    #[tokio::test]
    async fn undo_leaves_the_choices_of_another_address_alone() {
        let host = || "myapp.example.com".to_string();
        let signed_in =
            AddressAudience::signed_in(crate::reachability::model::GateKind::Temps, None);
        for (not_ours, kept) in [
            (Some(NotOurs::Reattached), true),
            (Some(NotOurs::Moved), true),
            (Some(NotOurs::OtherUse), false),
            (None, false),
        ] {
            let ops = Fake {
                not_ours,
                audience: Mutex::new(Some(signed_in.clone())),
                http_policy: Mutex::new(Some(HttpPolicy::HttpsOnly)),
                ..Default::default()
            };
            let mut journal = vec![
                done(
                    Intent::AddressAudience {
                        hostname: host(),
                        before: AddressAudience::public(),
                        after: signed_in.clone(),
                    },
                    RunResource::AddressAudience {
                        hostname: host(),
                        before: AddressAudience::public(),
                        after: signed_in.clone(),
                    },
                ),
                done(
                    Intent::HttpPolicy {
                        hostname: host(),
                        before: None,
                        after: HttpPolicy::HttpsOnly,
                    },
                    RunResource::HttpPolicy {
                        hostname: host(),
                        before: None,
                        after: HttpPolicy::HttpsOnly,
                    },
                ),
            ];
            for entry in &mut journal {
                entry.undo_decision = Some(Decision::Overwrite);
            }
            let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
            assert_eq!(outcome.stopped, None, "{not_ours:?}: {:?}", outcome.results);
            let expected = if kept {
                JournalState::Kept
            } else {
                JournalState::Absent
            };
            assert!(
                journal.iter().all(|e| e.state == expected),
                "{not_ours:?}: {:?}",
                outcome.results
            );
            assert_eq!(
                ops.calls().iter().any(|c| c.starts_with("set_")),
                !kept,
                "{not_ours:?}: {:?}",
                ops.calls()
            );
        }
    }

    /// Not being able to tell whose the address is removes nothing.
    #[tokio::test]
    async fn undo_stops_when_it_cannot_tell_whose_the_address_is() {
        let ops = Fake {
            fail: vec!["address_not_ours"],
            ..Default::default()
        };
        let mut journal = direct_managed_journal();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Failed(why)) if why.contains("myapp.example.com")),
            "{:?}",
            outcome.stopped
        );
        assert!(journal.iter().all(|e| e.state == JournalState::Done));
        assert!(ops.calls().is_empty(), "{:?}", ops.calls());
    }

    /// A tunnel an address that moved away is still published through is not
    /// removed without asking, though the run set that address up.
    #[tokio::test]
    async fn undo_asks_before_removing_the_tunnel_of_an_address_that_moved_away() {
        let ops = Fake {
            detach: Some(DomainDetach::Moved),
            not_ours: Some(NotOurs::Moved),
            served: Mutex::new(vec!["myapp.example.com".into()]),
            ..Default::default()
        };
        let mut journal = vec![
            done(
                Intent::Connector {
                    name: "home".into(),
                },
                RunResource::Connector {
                    id: 9,
                    name: "home".into(),
                },
            ),
            done(
                Intent::CustomDomain {
                    domain: "myapp.example.com".into(),
                    environment_id: 7,
                },
                RunResource::CustomDomain {
                    id: 50,
                    domain: "myapp.example.com".into(),
                },
            ),
        ];
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert!(
            matches!(&outcome.stopped, Some(Stop::Conflict(_))),
            "{:?}",
            outcome.stopped
        );
        assert!(
            !ops.calls()
                .iter()
                .any(|c| c.starts_with("mark_tunnel_deleting") || c.starts_with("delete_tunnel")),
            "{:?}",
            ops.calls()
        );
    }

    /// An address already gone is settled as removed, with its choices, and
    /// the undo finishes.
    #[tokio::test]
    async fn undo_settles_an_address_already_gone_with_its_choices() {
        let ops = Fake {
            detach: Some(DomainDetach::Gone),
            ..Default::default()
        };
        let mut journal = attached_with_choices();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        assert_eq!(outcome.results.len(), 3, "{:?}", outcome.results);
        assert!(outcome.results.iter().all(|r| r.ok && r.kept.is_none()));
        assert!(outcome.results[0].label.contains("removed already"));
        assert!(journal.iter().all(|e| e.state == JournalState::Absent));
    }

    /// ADR 065 D4: a Serve entry another setup still uses keeps the address
    /// it serves, and who that address is for: neither is removed.
    #[tokio::test]
    async fn undo_keeps_the_address_a_shared_serve_entry_still_serves() {
        let why = "homelab still serves it for another setup (set up on 3 October)";
        let ops = Fake {
            reachable: true,
            serve_status: Mutex::new(Some(applied())),
            serve_release: Some(ServeRelease::Kept(why.into())),
            ..Default::default()
        };
        let record = execute(&serve_input(), &ops, &Saved::default(), timing()).await;
        let mut journal = record.journal.clone();
        let before = ops.calls().len();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        let undone = ops.calls()[before..].to_vec();
        assert!(
            !undone.iter().any(|c| c.starts_with("detach_domain")),
            "{undone:?}"
        );
        assert!(
            !undone.iter().any(|c| c.starts_with("set_address_audience")),
            "{undone:?}"
        );
        // The address was attached already private, so who it is for goes
        // (or stays) with it: kept, with why.
        let result = outcome
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::CustomDomain { .. }))
            .unwrap_or_else(|| panic!("no address result in {:?}", outcome.results));
        assert_eq!(result.kept.as_deref(), Some(why), "{result:?}");
        assert!(
            outcome
                .results
                .iter()
                .all(|r| r.kept.as_deref() == Some(why)),
            "{:?}",
            outcome.results
        );
    }

    /// A failed run says what it left in place and why, never that it was
    /// removed.
    #[test]
    fn a_rolled_back_run_says_what_it_kept() {
        let resource = |id| RunResource::CustomDomain {
            id,
            domain: "myapp.example.com".into(),
        };
        let removed = UndoResult::done(resource(1), "Removed myapp.example.com");
        let kept = UndoResult::kept(
            resource(2),
            "Kept the certificate record for myapp.example.com",
            "another project uses it.",
        );
        let said = "Kept the certificate record for myapp.example.com: another project uses it.";
        assert_eq!(
            rolled_back(std::slice::from_ref(&removed), &[]),
            "What this run had created was removed."
        );
        assert_eq!(
            rolled_back(std::slice::from_ref(&kept), &[]),
            format!("{said} Nothing this run had created was removed.")
        );
        let both = [removed, kept];
        assert_eq!(
            rolled_back(&both, &[]),
            format!("{said} The rest of what this run had created was removed.")
        );
        assert_eq!(
            rolled_back(&both, &["Removed the record".into()]),
            format!("{said} Could not remove everything this run created: Removed the record.")
        );
    }

    /// Another operator added the same address between the run's check and
    /// its own create, which then failed: that row is theirs. The run never
    /// adopts it by name, so rolling the failed run back never removes it.
    #[tokio::test]
    async fn an_address_someone_else_created_meanwhile_is_never_adopted_nor_removed() {
        let input = RunInput {
            steps: steps(&[StepKind::AttachDomain]),
            ..token_input()
        };
        let intent = Intent::CustomDomain {
            domain: input.address.clone(),
            environment_id: input.environment_id,
        };
        let ops = Fake {
            fail: vec!["attach_domain"],
            ..Default::default()
        };
        // What a lookup by name would find now: the other operator's row.
        ops.found.lock().expect("lock").push((
            intent.key(0),
            RunResource::CustomDomain {
                id: 77,
                domain: input.address.clone(),
            },
        ));
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert_eq!(record.state, RunState::Failed, "{:?}", record.error);
        assert!(
            !record
                .created()
                .iter()
                .any(|r| matches!(r, RunResource::CustomDomain { .. })),
            "{:?}",
            record.journal
        );
        assert!(
            !ops.calls().iter().any(|c| c.starts_with("detach_domain")),
            "{:?}",
            ops.calls()
        );
    }

    /// ADR 065 D4: a Serve entry another setup still uses keeps who its
    /// address is for, even on an address that was there before this run:
    /// undo never makes the other setup's private address public.
    #[tokio::test]
    async fn a_shared_serve_entry_keeps_who_an_existing_address_is_for() {
        let why = "homelab still serves it for another setup (set up on 3 October)";
        let input = serve_input();
        let ops = Fake {
            reachable: true,
            existing_domain: Some((50, input.environment_id)),
            serve_status: Mutex::new(Some(applied())),
            serve_release: Some(ServeRelease::Kept(why.into())),
            ..Default::default()
        };
        let record = execute(&input, &ops, &Saved::default(), timing()).await;
        assert!(
            !record
                .created()
                .iter()
                .any(|r| matches!(r, RunResource::CustomDomain { .. })),
            "the address was there before: {:?}",
            record.created()
        );
        let mut journal = record.journal.clone();
        let before = ops.calls().len();
        let outcome = undo(&mut journal, &ops, 0, &Journaled::default()).await;
        assert_eq!(outcome.stopped, None, "{:?}", outcome.results);
        let undone = ops.calls()[before..].to_vec();
        assert!(
            !undone.iter().any(|c| c.starts_with("set_address_audience")),
            "{undone:?}"
        );
        let audience = outcome
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::AddressAudience { .. }))
            .expect("the audience's result");
        assert_eq!(audience.kept.as_deref(), Some(why), "{audience:?}");
    }

    /// ADR 065 D4: an undo that kept a shared Serve entry, then stopped on
    /// a failed Service lookup with that journal saved, is retried from it:
    /// the address the other setup still serves stays, with who it is for.
    #[tokio::test]
    async fn a_retried_service_undo_keeps_the_address_a_shared_entry_serves() {
        let record = execute(
            &service_input(),
            &approved_service(),
            &Saved::default(),
            timing(),
        )
        .await;
        assert_eq!(record.state, RunState::Succeeded, "{:?}", record.error);
        let mut journal = record.journal.clone();
        let why = "homelab still serves it for another setup (set up on 3 October)";
        let first = Fake {
            serve_release: Some(ServeRelease::Kept(why.into())),
            fail: vec!["service_entries"],
            ..Default::default()
        };
        let outcome = undo(&mut journal, &first, 0, &Journaled::default()).await;
        assert!(outcome.stopped.is_some(), "{:?}", outcome.results);
        assert!(
            !first.calls().iter().any(|c| c.starts_with("detach_domain")),
            "{:?}",
            first.calls()
        );

        // That journal was saved; the retry starts from it, the entry
        // still shared.
        let retry = Fake {
            service_entries: Mutex::new(vec![homelab_entry()]),
            serving: Mutex::new(vec!["homelab".into()]),
            ..Default::default()
        };
        let outcome = undo(&mut journal, &retry, 0, &Journaled::default()).await;
        let calls = retry.calls();
        assert!(
            !calls
                .iter()
                .any(|c| c.starts_with("detach_domain") || c.starts_with("set_address_audience")),
            "{calls:?}"
        );
        let address = outcome
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::CustomDomain { .. }))
            .expect("the address's result");
        assert!(address.kept.is_some(), "{address:?}");
    }
}
