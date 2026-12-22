// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Gathers the facts [`compute`](super::compute) and [`plan`](super::plan)
//! judge, stores plans, starts, resumes, reconciles and undoes runs, and
//! tells the IP access service how visitors arrive (ADR 064 D3, D4, D9).
//!
//! A plan is stored for [`PLAN_TTL`] with a fingerprint of what it depends
//! on; `apply` recomputes it and, when anything changed, creates nothing and
//! answers with the new plan ([`ReachabilityError::Stale`]).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use futures::future::join_all;
use sea_orm::{
    ActiveModelTrait, ColumnTrait, DatabaseConnection, EntityTrait, PaginatorTrait, QueryFilter,
    QueryOrder, QuerySelect, Set,
};
use serde_json::Value;

use super::probe_cache::{ProbeMode, Probes};
use temps_config::ConfigService;
use temps_core::public_hostname::PublicHostnameStrategy;
use temps_core::tailnet::TailscaleReport;
use temps_core::ways_in::{
    only_private, private_allow_list_message, AddressWayIn, EnvironmentWaysIn, PrivateAllowList,
    WayInKind, WaysInError,
};
use temps_core::worker_ingress::{
    address_scope, effective_public_address, parse_reported_ip, private_address_id, AddressScope,
    ReportedInterface,
};
use temps_dns::services::provider_service::{
    AddManagedDomainRequest, CreateProviderRequest, UpdateManagedDomainRequest,
};
use temps_dns::{
    CloudflareCredentials, DnsProviderService, DnsProviderType, DnsRecordContent, DnsRecordRequest,
    DnsRecordType, ManagedDnsRecordService, OwnershipScope, ProviderCredentials,
};
use temps_domains::DomainService;
use temps_entities::audience::via;
use temps_entities::{
    deployment_containers, dns_managed_record_states, domains, environment_domains, environments,
    ingress_connectors, node_public_ingress, nodes, project_custom_domains,
    project_ip_access_rules, projects, reachability_plans, reachability_runs,
    tailnet_serve_entries, teams, users,
};
use temps_projects::{CustomDomainService, OwnedDomainDelete};
use thiserror::Error;
use tracing::{debug, info, warn};

use super::access::{self as access_api, AccessPolicyAnswer, ACCESS_TUNNEL_ONLY};
use super::access_service::AccessProviderService;
use super::certificate_check;
use super::certificate_check::Listener;
use super::compute::{
    address_reachability, control_plane_origin, is_local_only, needs_lookup, overall_state,
    summary, AddressFacts, AddressInput, ControlPlaneHost, ControlPlaneOrigin, DirectIngress,
    InsideCheck, PrivateBinding, PrivateFacts, Resolution, ServeEntryState, TailnetFacts,
    TunnelState, PRIVATE_COMMAND,
};
use super::edge_rules::HttpPolicy;
use super::model::ServiceDefinition;
use super::model::{
    AccessBinding, AddressAudience, AddressReachability, AddressSource, ApplyRequest, Audience,
    DecideRequest, Decision, DnsRecordState, EnvironmentReachability, GateAllowList, GateKind,
    Intent, JournalEntry, JournalState, PlanOptionKind, PlanRequest, PlannedRecord, PreviousChoice,
    ReachabilityChoices, ReachabilityPlan, ResumeRequest, RunResource, RunState, RunStep,
    RunStepStatus, RunView, StepKind, UndoResult,
};
use super::plan::{
    access_choice, access_policy_answer, AccessChoice, AccessProviderFact, FIELD_ACCESS_PROVIDER,
};
use super::plan::{
    address_for_audience, choice, chosen_dns_proxy, chosen_http_policy, direct_for,
    environment_hosts_tunnel, fingerprint, gate_allow_answer, guess_zone, place_dns_proxy_note,
    place_http_policy_steps, plan, planned_record, private_worker, record_type_of, records_to_read,
    tunnel_domain_for, tunnel_route, unique_tunnel_name, zone_for, NamedId, PlanFacts,
    PrivateWorkerFact, ServeEntryFact, ServiceSeen, TailnetWorkerFact, ZoneFact, FIELD_ADDRESS,
    FIELD_DNS_PROVIDER, FIELD_DNS_PROXY, FIELD_HTTP_POLICY, FIELD_TOKEN,
};
use super::run::{
    created, decide, execute, reconcile_journal, resume, undo, undo_conflict_message, AccessRun,
    CertificateState, CertificateUndo, DomainDetach, NewTunnel, ProviderRun, RunInput, RunOps,
    RunRecord, RunSink, ServeTarget, ServicePlan, Stop, Timing, TunnelStatus, UndoOutcome,
    WriteError, ZoneState,
};
use super::token_check::{
    check_token, check_token_matching, TokenCheckRequest, TokenCheckResult, ZoneMatch,
};
use crate::error::IngressError;
use crate::providers::Tailnet;
use crate::registry::ProviderRegistry;
use crate::service::{
    HostnameMode, IngressConnectorService, SetHostnameChoiceRequest, TunnelMoveGuard,
};

/// The DNS controller stamped on records a run sets.
const DNS_CONTROLLER: &str = "reachability";
/// How long one DNS lookup may take before the address is `unknown`.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);
pub(super) const CONTROL_PLANE: &str = "control-plane";
/// How long a stored plan can be applied.
pub const PLAN_TTL: chrono::Duration = chrono::Duration::minutes(15);

/// The audiences `choices` judges, in the order the console shows them
/// (ADR 069 D3): `signed_in` once per gate.
const CHOICE_ORDER: [(Audience, GateKind); 5] = [
    (Audience::Public, GateKind::Temps),
    (Audience::SignedIn, GateKind::Temps),
    (Audience::SignedIn, GateKind::CloudflareAccess),
    (Audience::Private, GateKind::Temps),
    (Audience::TailnetUsers, GateKind::Temps),
];

/// How often orphaned runs are reconciled and expired plans purged.
pub const RECONCILE_EVERY: Duration = Duration::from_secs(60);
const RECOVERING: &str = "Recovering an interrupted setup: Temps is checking what its unfinished \
                              steps made before it can be resumed or undone.";

/// The states of a run something is carrying, or must recover.
const UNFINISHED: [&str; 3] = ["running", "undoing", "recovering"];

#[derive(Debug, Error)]
pub enum ReachabilityError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Conflict(String),
    #[error(transparent)]
    Ingress(#[from] IngressError),
    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
    #[error("Could not read the settings: {0}")]
    Settings(String),
    #[error("Could not read the settings: {0}")]
    Config(#[from] temps_config::ConfigServiceError),
    #[error("Could not read this Temps install's id, which marks what it owns: {0}")]
    InstallId(String),
    /// The plan no longer matches the cluster: nothing was created, and
    /// `plan` is the current one to review.
    #[error("{reason}")]
    Stale {
        reason: String,
        plan: Box<ReachabilityPlan>,
    },
}

impl From<ReachabilityError> for temps_core::problemdetails::Problem {
    fn from(error: ReachabilityError) -> Self {
        use axum::http::StatusCode;
        let error = match error {
            ReachabilityError::Ingress(inner) => return inner.into(),
            ReachabilityError::Stale { reason, plan } => {
                let problem = temps_core::problemdetails::new(StatusCode::CONFLICT)
                    .with_title("The Plan Changed")
                    .with_detail(reason);
                return match serde_json::to_value(&*plan) {
                    Ok(plan) => problem.with_value("plan", plan),
                    Err(_) => problem,
                };
            }
            other => other,
        };
        let (status, title) = match &error {
            ReachabilityError::NotFound(_) => (StatusCode::NOT_FOUND, "Not Found"),
            ReachabilityError::Validation(_) => {
                (StatusCode::BAD_REQUEST, "Cannot Make It Reachable")
            }
            ReachabilityError::Conflict(_) => (StatusCode::CONFLICT, "Cannot Make It Reachable"),
            ReachabilityError::Ingress(_)
            | ReachabilityError::Stale { .. }
            | ReachabilityError::Database(_)
            | ReachabilityError::Settings(_)
            | ReachabilityError::Config(_)
            | ReachabilityError::InstallId(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Reachability Error")
            }
        };
        temps_core::problemdetails::new(status)
            .with_title(title)
            .with_detail(error.to_string())
    }
}

/// The services a run and the facts come from. Resolved once every plugin
/// has registered (the projects plugin loads after this one).
pub struct ReachabilityDeps {
    pub db: Arc<DatabaseConnection>,
    pub connectors: Arc<IngressConnectorService>,
    pub dns_providers: Arc<DnsProviderService>,
    pub records: Arc<ManagedDnsRecordService>,
    pub custom_domains: Arc<CustomDomainService>,
    pub domains: Arc<DomainService>,
    pub config: Arc<ConfigService>,
    /// Saved Cloudflare Access tokens and their apps (ADR 065 D9).
    pub access: Arc<AccessProviderService>,
    /// The control plane's own public address, as the server detects it:
    /// what a direct way in points DNS at when the edge target is no
    /// address. Never the console hostname's resolution.
    pub public_address: Arc<dyn temps_core::server_public_address::ServerPublicAddress>,
}

/// A run's or an undo's hold on its environment, from before it changes
/// anything until it is over. Dropping it, however that ends (done, failed,
/// panicked, or cancelled with its request while starting), frees the
/// environment for other runs and forgets the answers cached for it: what
/// changed answers differently now. A run left `running` by one that ended
/// early is then the reconciler's to recover.
struct EnvironmentClaim {
    active: Arc<Mutex<HashSet<i32>>>,
    probes: Arc<Probes>,
    environment_id: i32,
}

impl EnvironmentClaim {
    /// Hold the environment for a new run, a resume or an undo. `busy` says
    /// what is holding it when something is.
    ///
    /// Held before looking for an unfinished run, so a run that is still
    /// going answers `busy`; one nothing carries any more (cancelled while it
    /// was being recorded, or cut off by a restart) is refused until the
    /// reconciler has settled what it made. Starting before that could make
    /// the same things twice, and would keep the reconciler away from it.
    async fn for_run(
        db: &sea_orm::DatabaseConnection,
        active: &Arc<Mutex<HashSet<i32>>>,
        probes: &Arc<Probes>,
        environment_id: i32,
        busy: &str,
    ) -> Result<Self, ReachabilityError> {
        let claim = Self::take(active, probes, environment_id)?
            .ok_or_else(|| ReachabilityError::Conflict(busy.to_string()))?;
        let unfinished = reachability_runs::Entity::find()
            .filter(reachability_runs::Column::EnvironmentId.eq(environment_id))
            .filter(reachability_runs::Column::State.is_in(UNFINISHED))
            .one(db)
            .await?;
        if unfinished.is_some() {
            return Err(ReachabilityError::Conflict(format!(
                "{RECOVERING} Try again in a minute."
            )));
        }
        Ok(claim)
    }

    /// Hold the environment, unless something already does.
    fn take(
        active: &Arc<Mutex<HashSet<i32>>>,
        probes: &Arc<Probes>,
        environment_id: i32,
    ) -> Result<Option<Self>, ReachabilityError> {
        let mut held = active
            .lock()
            .map_err(|_| ReachabilityError::Conflict("Try again in a moment.".into()))?;
        Ok(held.insert(environment_id).then(|| Self {
            active: Arc::clone(active),
            probes: Arc::clone(probes),
            environment_id,
        }))
    }
}

impl Drop for EnvironmentClaim {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.environment_id);
        }
        self.probes.forget_environment(self.environment_id);
    }
}

pub struct ReachabilityService {
    pub(super) deps: Arc<ReachabilityDeps>,
    http: reqwest::Client,
    /// The tailnet planning and applying ask about (ADR 065 D2).
    tailnet: Arc<Tailnet>,
    /// Environments with a run in progress: one at a time each.
    active: Arc<Mutex<HashSet<i32>>>,
    timing: Timing,
    /// The providers whose steps runs hand over (ADR-117 D3).
    providers: ProviderRegistry,
    /// What addresses answered lately, for reads of an environment's
    /// reachability (see [`super::probe_cache`]).
    probes: Arc<Probes>,
    /// Tests stop an undo just before its last save here (signalling the
    /// first, waiting for the second) to run something in between.
    #[cfg(test)]
    before_undo_save: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
}

/// The environment and project a request is about.
pub(super) struct Scope {
    pub(super) project: projects::Model,
    pub(super) environment: environments::Model,
}

/// What the service knows about an environment's addresses.
pub(super) struct Gathered {
    pub(super) addresses: Vec<AddressInput>,
    /// Public hostnames that reach one Compose service of the environment:
    /// its generated `<service>--<env>` names and service custom domains.
    /// Not addresses Make it reachable manages, but they open the same app.
    pub(super) service_addresses: Vec<String>,
    pub(super) running_on: Vec<String>,
    /// Every container of the current deployment runs on a worker, which is
    /// what a tunnel can carry (ADR 058).
    pub(super) on_workers: bool,
    /// At least one container runs on a worker: a mixed deployment is the
    /// workers' to serve privately (ADR-115 D1), never node 0's alone.
    pub(super) some_on_workers: bool,
    pub(super) deployed: bool,
}

impl ReachabilityService {
    pub fn new(deps: ReachabilityDeps) -> Self {
        let http = temps_core::http_client::client_builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();
        Self {
            deps: Arc::new(deps),
            tailnet: Arc::new(Tailnet::new()),
            http,
            active: Arc::new(Mutex::new(HashSet::new())),
            timing: Timing::default(),
            providers: ProviderRegistry::builtin(),
            probes: Arc::new(Probes::default()),
            #[cfg(test)]
            before_undo_save: None,
        }
    }

    fn ops(&self, project_id: Option<i32>, environment_id: Option<i32>) -> LiveOps {
        LiveOps {
            deps: self.deps.clone(),
            http: self.http.clone(),
            providers: self.providers.clone(),
            tailnet: self.tailnet.clone(),
            project_id,
            environment_id,
        }
    }

    fn owned(&self, environment_id: Option<i32>) -> bool {
        match (environment_id, self.active.lock()) {
            (Some(id), Ok(active)) => active.contains(&id),
            _ => false,
        }
    }

    /// Reconcile now, then every [`RECONCILE_EVERY`].
    pub fn start_reconciler(self: Arc<Self>) {
        tokio::spawn(async move {
            loop {
                self.reconcile().await;
                tokio::time::sleep(RECONCILE_EVERY).await;
            }
        });
    }

    /// A run no task of this process is carrying (Temps restarted during
    /// it) cannot finish by itself: mark it `recovering`, resolve every
    /// pending journal entry by lookup, then mark it `interrupted` so it can
    /// be resumed or undone. Also purges expired plans, and Serve entries an
    /// undo left to an address that no longer uses them.
    pub async fn reconcile(&self) {
        let db = self.deps.db.as_ref();
        match reachability_plans::Entity::delete_many()
            .filter(reachability_plans::Column::ExpiresAt.lt(Utc::now()))
            .exec(db)
            .await
        {
            Ok(done) if done.rows_affected > 0 => {
                info!(
                    purged = done.rows_affected,
                    "purged expired reachability plans"
                )
            }
            Ok(_) => {}
            Err(error) => warn!(%error, "could not purge expired reachability plans"),
        }
        match super::serve_entries::retire_unused(db).await {
            Ok(retired) if retired > 0 => info!(
                retired,
                "taking Serve entries no address uses any more off their workers"
            ),
            Ok(_) => {}
            Err(error) => warn!(%error, "could not retire unused Serve entries"),
        }
        let orphans = match reachability_runs::Entity::find()
            .filter(reachability_runs::Column::State.is_in(UNFINISHED))
            .all(db)
            .await
        {
            Ok(rows) => rows,
            Err(error) => {
                warn!(%error, "could not read reachability runs to reconcile");
                return;
            }
        };
        for row in orphans {
            if self.owned(row.environment_id) {
                continue;
            }
            self.recover(row).await;
        }
    }

    async fn recover(&self, row: reachability_runs::Model) {
        let db = self.deps.db.as_ref();
        let id = row.id;
        let was = RunState::parse(&row.state);
        // A journal or step list this Temps cannot read in full (a newer
        // one wrote it, then was rolled back) is left exactly as it is:
        // reconciling the part it reads and saving that would drop the rest.
        let mut journal = match journal_to_recover(&row) {
            Ok(journal) => journal,
            Err(error) => {
                warn!(
                    run_id = id,
                    %error,
                    "a reachability run was written by a newer Temps; leaving it untouched \
                     for that version to recover"
                );
                return;
            }
        };
        let mut active: reachability_runs::ActiveModel = row.clone().into();
        // Every write is made only over the version this sweep read (or
        // wrote): an undo or decision saved meanwhile is never overwritten,
        // and the run is left to the next pass.
        let mut seen = (row.state.clone(), row.updated_at);
        if was != RunState::Recovering {
            active.state = Set(RunState::Recovering.as_str().to_string());
            active.error = Set(Some(RECOVERING.to_string()));
            active.updated_at = Set(Utc::now());
            active.finished_at = Set(None);
            match save_if_unchanged(db, id, &seen.0, seen.1, active.clone()).await {
                Ok(saved) => seen = (saved.state, saved.updated_at),
                Err(ReachabilityError::Conflict(_)) => {
                    debug!(
                        run_id = id,
                        "a reachability run changed after the reconciler read it; left for the \
                         next pass"
                    );
                    return;
                }
                Err(error) => {
                    warn!(run_id = id, %error, "could not mark a reachability run recovering");
                    return;
                }
            }
        }
        // An undo parked here (waiting on an agent to take a Serve entry
        // off, or a tunnel to go) carries on as an undo, never as a setup
        // to resume.
        let undoing =
            was == RunState::Undoing || row.undo.is_some() || journal.iter().any(|e| e.deleting);
        let ops = self.ops(row.project_id, row.environment_id);
        let outcome = reconcile_journal(&mut journal, &ops, id, Utc::now()).await;
        active.journal = Set(serde_json::to_value(&journal).unwrap_or(Value::Array(vec![])));
        active.updated_at = Set(Utc::now());
        if outcome.pending > 0 {
            // Stays recovering; the next pass looks again.
            let mut message = format!(
                "{RECOVERING} {} still cannot be told{}; Temps looks again every minute and never \
                 makes anything twice.",
                match outcome.pending {
                    1 => "One step".to_string(),
                    n => format!("{n} steps"),
                },
                outcome
                    .errors
                    .first()
                    .map(|e| format!(" ({e})"))
                    .unwrap_or_default()
            );
            if !outcome.check_by_hand.is_empty() {
                message.push_str(&format!(
                    " It has been more than an hour: {}",
                    outcome.check_by_hand.join(" ")
                ));
            }
            active.state = Set(RunState::Recovering.as_str().to_string());
            active.error = Set(Some(message));
            warn!(
                run_id = id,
                pending = outcome.pending,
                "could not recover a reachability run yet"
            );
        } else if undoing {
            match journal.iter().find(|e| e.state == JournalState::Conflict) {
                Some(entry) => {
                    active.state = Set(RunState::UndoPaused.as_str().to_string());
                    active.error = Set(Some(format!(
                        "Undo stopped: {}",
                        undo_conflict_message(entry)
                    )));
                }
                // What undo waited on was the last of it: undone.
                None if created(&journal).is_empty() => {
                    active.state = Set(RunState::Undone.as_str().to_string());
                    active.error = Set(None);
                    active.live_url = Set(None);
                }
                None => {
                    active.state = Set(RunState::Failed.as_str().to_string());
                    active.error = Set(Some(
                        "Undo was waiting for something to be removed, and it is settled now. \
                         Undo again to finish removing what this run made."
                            .to_string(),
                    ));
                }
            }
            active.finished_at = Set(Some(Utc::now()));
            info!(
                run_id = id,
                conflicts = outcome.conflicts,
                "recovered a reachability run that was being undone"
            );
        } else if outcome.conflicts > 0 {
            active.state = Set(RunState::Conflict.as_str().to_string());
            active.error = Set(Some(
                "Someone else changed a DNS record this run was setting. Temps leaves it alone: \
                 decide whether to keep that value or let Temps set it, then resume or undo."
                    .to_string(),
            ));
            active.finished_at = Set(Some(Utc::now()));
            info!(
                run_id = id,
                "a recovered reachability run has a conflict to decide"
            );
        } else {
            active.state = Set(RunState::Interrupted.as_str().to_string());
            active.error = Set(Some(format!(
                "This run stopped before it finished{}. What it had made is listed: resume it \
                 to carry on, or undo it to remove exactly that.",
                match outcome.resolved {
                    0 => String::new(),
                    1 => "; one unfinished step was checked".to_string(),
                    n => format!("; {n} unfinished steps were checked"),
                }
            )));
            active.finished_at = Set(Some(Utc::now()));
            info!(
                run_id = id,
                resolved = outcome.resolved,
                "recovered an interrupted reachability run"
            );
        }
        match save_if_unchanged(db, id, &seen.0, seen.1, active).await {
            Ok(_) => {}
            Err(ReachabilityError::Conflict(_)) => debug!(
                run_id = id,
                "a reachability run changed while the reconciler recovered it; its result was \
                 not saved over that, and the next pass looks again"
            ),
            Err(error) => {
                warn!(run_id = id, %error, "could not save a recovered reachability run")
            }
        }
    }

    // ----- scope and facts ----------------------------------------------

    pub(super) async fn scope(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Scope, ReachabilityError> {
        let project = projects::Entity::find_by_id(project_id)
            .filter(projects::Column::IsDeleted.eq(false))
            .one(self.deps.db.as_ref())
            .await?
            .ok_or_else(|| {
                ReachabilityError::NotFound(format!("Project {project_id} not found"))
            })?;
        let environment = environments::Entity::find_by_id(environment_id)
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null())
            .one(self.deps.db.as_ref())
            .await?
            .ok_or_else(|| {
                ReachabilityError::NotFound(format!(
                    "Environment {environment_id} not found in project {project_id}"
                ))
            })?;
        Ok(Scope {
            project,
            environment,
        })
    }

    /// Node 0 as a private worker (ADR-115 D6), when the operator lets the
    /// control plane serve private addresses.
    async fn control_plane_private_fact(
        &self,
    ) -> Result<Option<PrivateWorkerFact>, ReachabilityError> {
        let consent =
            temps_config::private_ingress::PrivateIngressService::new(self.deps.db.clone(), None)
                .get()
                .await
                .map_err(|e| ReachabilityError::Settings(e.to_string()))?;
        if consent.is_none() {
            return Ok(None);
        }
        let row = node_public_ingress::Entity::find_by_id(temps_core::CONTROL_PLANE_NODE_ID)
            .one(self.deps.db.as_ref())
            .await?;
        Ok(control_plane_private_fact(consent.as_ref(), row.as_ref()))
    }

    pub(super) async fn settings(&self) -> Result<temps_config::AppSettings, ReachabilityError> {
        Ok(self.deps.config.get_settings().await?)
    }

    /// Every address attached to the environment: the generated hostname,
    /// environment domains and custom domains (redirects and wildcards left
    /// out: nobody lands on those to use the app).
    pub(super) async fn gather(
        &self,
        project: &projects::Model,
        environment: &environments::Model,
        preview_domain: &str,
    ) -> Result<Gathered, ReachabilityError> {
        let mut service_addresses = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut addresses = Vec::new();
        let expand = |domain: &str| expand_environment_domain(domain, preview_domain);
        let mut push = |address: String,
                        audience: Audience,
                        source,
                        id: Option<i32>,
                        private: Option<PrivateBinding>| {
            if !address.is_empty() && !address.starts_with("*.") && seen.insert(address.clone()) {
                addresses.push(AddressInput {
                    address,
                    audience,
                    source,
                    custom_domain_id: id,
                    private,
                });
            }
        };
        let customs = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::EnvironmentId.eq(environment.id))
            .order_by_asc(project_custom_domains::Column::Id)
            .all(self.deps.db.as_ref())
            .await?;
        for custom in customs {
            if custom.service_name.is_some()
                && custom.redirect_to.is_none()
                && Audience::parse(&custom.audience) == Audience::Public
                && !custom.domain.starts_with("*.")
            {
                service_addresses.insert(custom.domain.trim_end_matches('.').to_ascii_lowercase());
            }
            if custom.redirect_to.is_some() || custom.service_name.is_some() {
                continue;
            }
            let audience = Audience::parse(&custom.audience);
            push(
                custom.domain.trim_end_matches('.').to_ascii_lowercase(),
                audience,
                AddressSource::CustomDomain,
                Some(custom.id),
                audience.is_private().then(|| PrivateBinding {
                    address_id: private_address_id(true, custom.id),
                    range: custom.private_range.clone(),
                    node_id: custom.private_node_id,
                    listener: custom.private_listener.clone(),
                    via: custom.private_via.clone(),
                    service: custom.private_service.clone(),
                }),
            );
        }
        let env_domains = environment_domains::Entity::find()
            .filter(environment_domains::Column::EnvironmentId.eq(environment.id))
            .order_by_asc(environment_domains::Column::Id)
            .all(self.deps.db.as_ref())
            .await?;
        for domain in env_domains {
            let audience = Audience::parse(&domain.audience);
            // A label (no dot) is served under the preview domain: it is a
            // generated host, not one the user chose (ADR 068 D4). A tunnel
            // generated the others carrying a connector (D3).
            let source = if domain.generated_by_connector_id.is_some() {
                AddressSource::TunnelHost
            } else if domain.domain.contains('.') {
                AddressSource::EnvironmentDomain
            } else {
                AddressSource::Generated
            };
            push(
                expand(&domain.domain),
                audience,
                source,
                None,
                audience.is_private().then(|| PrivateBinding {
                    address_id: private_address_id(false, domain.id),
                    range: domain.private_range.clone(),
                    node_id: domain.private_node_id,
                    listener: domain.private_listener.clone(),
                    via: domain.private_via.clone(),
                    service: domain.private_service.clone(),
                }),
            );
        }
        if !preview_domain.trim().is_empty() && !environment.subdomain.is_empty() {
            // The generated hostname has no row; it is always public.
            push(
                expand(&environment.subdomain),
                Audience::Public,
                AddressSource::Generated,
                None,
                None,
            );
            if let Some(temps_entities::preset::PresetConfig::DockerCompose(config)) =
                project.preset_config.as_ref()
            {
                // The route table names each public Compose service the same
                // way, with the managed domain's hostname layout.
                let modes: HashMap<String, PublicHostnameStrategy> =
                    temps_entities::dns_managed_domains::Entity::find()
                        .all(self.deps.db.as_ref())
                        .await?
                        .into_iter()
                        .map(|d| {
                            (
                                d.domain.to_ascii_lowercase(),
                                PublicHostnameStrategy::from_db_str(&d.generated_hostname_mode),
                            )
                        })
                        .collect();
                let strategy =
                    temps_core::public_hostname_resolver::match_strategy(&modes, preview_domain);
                for label in
                    temps_entities::preset::compose_public_route_labels(&config.public_ports)
                {
                    service_addresses.insert(strategy.service_hostname(
                        preview_domain,
                        &environment.subdomain,
                        &label,
                    ));
                }
            }
        }

        let mut running_on = Vec::new();
        let mut on_workers = false;
        let mut some_on_workers = false;
        if let Some(deployment_id) = environment.current_deployment_id {
            let containers = deployment_containers::Entity::find()
                .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
                .filter(deployment_containers::Column::DeletedAt.is_null())
                .all(self.deps.db.as_ref())
                .await?;
            let node_ids: BTreeSet<i32> = containers.iter().filter_map(|c| c.node_id).collect();
            let names: HashMap<i32, String> = nodes::Entity::find()
                .filter(nodes::Column::Id.is_in(node_ids.iter().copied()))
                .all(self.deps.db.as_ref())
                .await?
                .into_iter()
                .map(|n| (n.id, n.name))
                .collect();
            let mut place = BTreeSet::new();
            for container in &containers {
                place.insert(match container.node_id {
                    Some(id) => names
                        .get(&id)
                        .cloned()
                        .unwrap_or_else(|| format!("node {id}")),
                    None => "the control plane".to_string(),
                });
            }
            running_on = place.into_iter().collect();
            on_workers = !containers.is_empty() && containers.iter().all(|c| c.node_id.is_some());
            some_on_workers = containers.iter().any(|c| c.node_id.is_some());
        }
        Ok(Gathered {
            addresses,
            service_addresses: service_addresses.into_iter().collect(),
            running_on,
            on_workers,
            some_on_workers,
            deployed: environment.current_deployment_id.is_some(),
        })
    }

    /// The control plane's origin address from what the server knows: the
    /// edge target when it is an address, else the address it detected for
    /// itself. Never the console hostname's resolution, which behind a CDN
    /// is the CDN's edge.
    pub(super) async fn control_plane_origin(
        &self,
        settings: &temps_config::AppSettings,
    ) -> ControlPlaneOrigin {
        let edge_is_address = settings
            .edge_target
            .as_deref()
            .map(str::trim)
            .is_some_and(|t| {
                t.trim_start_matches('[')
                    .trim_end_matches(']')
                    .parse::<IpAddr>()
                    .is_ok()
            });
        let detected = if edge_is_address {
            None
        } else {
            self.deps.public_address.detected_public_ip().await
        };
        control_plane_origin(settings.edge_target.as_deref(), detected)
    }

    /// The control plane's proxy and every worker's direct ingress, with the
    /// public addresses DNS would point at.
    pub(super) async fn directs(&self, settings: &temps_config::AppSettings) -> Vec<DirectIngress> {
        let mut directs = Vec::new();
        let server = self.deps.config.get_server_config();
        let takes_port_80 = server
            .address
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            == Some(80);
        if let ControlPlaneOrigin::Address { ip, .. } = self.control_plane_origin(settings).await {
            directs.push(DirectIngress {
                name: CONTROL_PLANE.to_string(),
                node_id: None,
                ips: vec![ip],
                takes_port_80,
                check_failed: None,
            });
        }

        let workers = nodes::Entity::find()
            .filter(nodes::Column::Role.eq("worker"))
            .filter(nodes::Column::Status.eq("active"))
            .filter(nodes::Column::PublicIngressEnabled.eq(true))
            .all(self.deps.db.as_ref())
            .await
            .unwrap_or_default();
        let ids: Vec<i32> = workers.iter().map(|w| w.id).collect();
        let rows: HashMap<i32, node_public_ingress::Model> = node_public_ingress::Entity::find()
            .filter(node_public_ingress::Column::NodeId.is_in(ids))
            .all(self.deps.db.as_ref())
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.node_id, row))
            .collect();
        for worker in workers {
            if worker.public_ingress_running != Some(true) {
                continue;
            }
            let Some(row) = rows.get(&worker.id) else {
                continue;
            };
            let interfaces: Vec<ReportedInterface> = row
                .interfaces
                .clone()
                .and_then(|v| serde_json::from_value(v).ok())
                .unwrap_or_default();
            let listening_http = row
                .listening
                .as_ref()
                .and_then(|l| l.get("http"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let Some(ip) = effective_public_address(
                row.public_address.as_deref(),
                listening_http.as_deref(),
                row.listen_address.as_deref(),
                &interfaces,
            )
            .filter(|ip| address_scope(*ip) == AddressScope::Public)
            // A worker's reported address inside a CDN's edge is the
            // CDN's, not the worker's: DNS never points at it.
            .filter(|ip| temps_core::known_proxies::known_proxy(*ip).is_none()) else {
                continue;
            };
            let check_failed = row.last_check.as_ref().and_then(|check| {
                (check.get("ok").and_then(Value::as_bool) == Some(false)).then(|| {
                    check
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("the last check failed")
                        .to_string()
                })
            });
            directs.push(DirectIngress {
                name: worker.name,
                node_id: Some(worker.id),
                ips: vec![ip],
                takes_port_80: row.http_port == 80 && listening_http.is_some(),
                check_failed,
            });
        }
        directs
    }

    /// Hostnames with a DNS record Temps manages outside the tunnels.
    async fn temps_managed(&self, hosts: &[String]) -> HashSet<String> {
        dns_managed_record_states::Entity::find()
            .filter(dns_managed_record_states::Column::Fqdn.is_in(hosts.iter().cloned()))
            .all(self.deps.db.as_ref())
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row.controller != "ingress-connector")
            .map(|row| row.fqdn.trim_end_matches('.').to_ascii_lowercase())
            .collect()
    }

    async fn tunnel_states(&self, hosts: &[String]) -> HashMap<String, TunnelState> {
        match self.deps.connectors.hostname_views(hosts).await {
            Ok(views) => views
                .into_iter()
                .map(|view| {
                    (
                        view.hostname.clone(),
                        TunnelState {
                            state: view.state,
                            connector_name: view.connector_name,
                            detail: view.detail,
                            has_candidates: !view.candidates.is_empty(),
                        },
                    )
                })
                .collect(),
            Err(error) => {
                warn!(%error, "could not read tunnel publishing state");
                HashMap::new()
            }
        }
    }

    /// What the control plane knows of the workers serving `addresses`'
    /// private ones (ADR 064 D7): their listeners and inside checks.
    async fn private_facts(&self, addresses: &[AddressInput]) -> HashMap<String, PrivateFacts> {
        let node_ids: BTreeSet<i32> = addresses
            .iter()
            .filter_map(|a| a.private.as_ref()?.node_id)
            .collect();
        if node_ids.is_empty() {
            return HashMap::new();
        }
        let db = self.deps.db.as_ref();
        let nodes: HashMap<i32, nodes::Model> = nodes::Entity::find()
            .filter(nodes::Column::Id.is_in(node_ids.iter().copied()))
            .all(db)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|n| (n.id, n))
            .collect();
        let mut rows: HashMap<i32, node_public_ingress::Model> =
            node_public_ingress::Entity::find()
                .filter(node_public_ingress::Column::NodeId.is_in(node_ids.iter().copied()))
                .all(db)
                .await
                .unwrap_or_default()
                .into_iter()
                .map(|row| (row.node_id, row))
                .collect();
        // ADR-115 D6: row 0 describes this machine only under the consent it
        // answers. Withdrawing or changing the consent stops serving at once,
        // while the row is deleted or replaced by the loop's next pass; a
        // consent that cannot be read is taken as none.
        let control_plane = temps_core::CONTROL_PLANE_NODE_ID;
        if let Some(row) = rows.remove(&control_plane) {
            let consent_at = temps_config::private_ingress::PrivateIngressService::new(
                self.deps.db.clone(),
                None,
            )
            .get()
            .await
            .inspect_err(|error| {
                warn!(%error, "could not read the private ingress consent for node 0's status");
            })
            .ok()
            .flatten()
            .map(|consent| consent.updated_at);
            if let Some(row) = current_control_plane_report(row, consent_at) {
                rows.insert(control_plane, row);
            }
        }
        // ADR 065 D4: the Serve entries of the addresses served through
        // tailscaled.
        let entries: Vec<tailnet_serve_entries::Model> = if addresses
            .iter()
            .any(|a| a.private.as_ref().is_some_and(PrivateBinding::on_tailscale))
        {
            tailnet_serve_entries::Entity::find()
                .filter(tailnet_serve_entries::Column::NodeId.is_in(node_ids.iter().copied()))
                .all(db)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let now = Utc::now();
        let mut facts: HashMap<String, PrivateFacts> = addresses
            .iter()
            .filter_map(|input| {
                let binding = input.private.as_ref()?;
                let node_id = binding.node_id?;
                let facts = if binding.on_tailscale() {
                    tailnet_facts_of(
                        binding,
                        node_id,
                        nodes.get(&node_id),
                        rows.get(&node_id),
                        entries
                            .iter()
                            .find(|e| e.node_id == node_id && e.address_id == binding.address_id),
                        now,
                    )
                } else {
                    private_facts_of(
                        binding,
                        node_id,
                        nodes.get(&node_id),
                        rows.get(&node_id),
                        now,
                    )
                };
                Some((input.address.clone(), facts))
            })
            .collect();
        // ADR 065 D6: who a `tailnet_users` address admits, and whether its
        // worker is sent it at all. One query for every listed address.
        let users_ids: Vec<String> = addresses
            .iter()
            .filter(|a| a.audience == Audience::TailnetUsers)
            .filter_map(|a| Some(a.private.as_ref()?.address_id.clone()))
            .collect();
        let listed: Result<Vec<temps_entities::address_tailnet_principals::Model>, String> =
            if users_ids.is_empty() {
                Ok(Vec::new())
            } else {
                temps_entities::address_tailnet_principals::Entity::find()
                    .filter(
                        temps_entities::address_tailnet_principals::Column::AddressId
                            .is_in(users_ids),
                    )
                    .all(db)
                    .await
                    .map_err(|e| e.to_string())
            };
        for input in addresses
            .iter()
            .filter(|a| a.audience == Audience::TailnetUsers)
        {
            let Some(binding) = input.private.as_ref() else {
                continue;
            };
            let Some(fact) = facts.get_mut(&input.address) else {
                continue;
            };
            let node = binding
                .node_id
                .and_then(|id| nodes.get(&id))
                .map(|n| n.name.clone())
                .unwrap_or_else(|| "the worker".to_string());
            let identity = temps_routes::route_sync::reports_capability(
                binding.node_id.and_then(|id| rows.get(&id)),
                temps_core::tailnet::CAPABILITY_TAILNET_IDENTITY,
            );
            fact.tailnet_users = if !identity {
                Some(format!(
                    "{} admits only listed tailnet users, and the agent on `{node}` cannot check \
                     who they are, so it is not given the address. Update the agent on `{node}`.",
                    input.address
                ))
            } else {
                match &listed {
                    Ok(rows) => {
                        let list = temps_entities::address_tailnet_principals::principals(
                            rows.iter().filter(|r| r.address_id == binding.address_id),
                        );
                        list.is_empty()
                            .then(|| temps_core::tailnet::messages::NOBODY_LISTED.to_string())
                    }
                    Err(error) => Some(format!(
                        "Temps could not read who {} admits: {error}",
                        input.address
                    )),
                }
            };
        }
        // ADR 065 D5: every host advertising a Service matches one of its
        // Serve entries, read with the cluster's credential.
        for input in addresses {
            let Some(binding) = input.private.as_ref() else {
                continue;
            };
            let (Some(service), Some(node_id)) = (binding.service.as_deref(), binding.node_id)
            else {
                continue;
            };
            if binding.via.as_deref() != Some(temps_entities::audience::via::TAILSCALE_SERVICE) {
                continue;
            }
            let Some(tailnet) = facts
                .get_mut(&input.address)
                .and_then(|f| f.tailnet.as_mut())
            else {
                continue;
            };
            let state = self
                .tailnet
                .service_hosts_state(
                    &self.deps.connectors,
                    self.deps.db.as_ref(),
                    service,
                    node_id,
                    &binding.address_id,
                    &tailnet.report,
                )
                .await;
            tailnet.service = Some(state);
        }
        facts
    }

    /// Judge each of `addresses`. The network checks of different addresses
    /// run at once, so a read waits for the slowest one, not for their sum;
    /// `mode` says whether a recent answer `environment_id` was given may
    /// stand in for one (see [`super::probe_cache`]).
    pub(super) async fn judge(
        &self,
        environment_id: i32,
        addresses: &[AddressInput],
        directs: &[DirectIngress],
        deployed: bool,
        environment_name: &str,
        mode: ProbeMode,
    ) -> Vec<AddressReachability> {
        let hosts: Vec<String> = addresses.iter().map(|a| a.address.clone()).collect();
        let tunnels = self.tunnel_states(&hosts).await;
        let managed = self.temps_managed(&hosts).await;
        let privates = self.private_facts(addresses).await;
        let key = self.deps.config.get_server_config().encryption_key.clone();
        // ADR 065 D10 and ADR 070 D4 settings, read once: each address then
        // runs all its checks in one future, so no address waits on
        // another's DNS before its gate or plain-HTTP check.
        let gates = self.signed_in_gates(&hosts).await;
        let policies = self.http_policies(&hosts).await;
        let judged = join_all(addresses.iter().map(|input| {
            let tunnel = tunnels.get(&input.address).cloned();
            let temps_managed_dns = managed.contains(&input.address);
            let private = privates.get(&input.address).cloned();
            let gate = gates.get(&input.address).cloned();
            let policy = policies.get(&input.address).copied();
            let key = key.clone();
            async move {
                let resolution = if needs_lookup(&input.address, deployed, tunnel.as_ref()) {
                    match self
                        .probes
                        .lookup(environment_id, &input.address, mode)
                        .await
                    {
                        Ok(ips) if ips.is_empty() => Resolution::NoRecord,
                        Ok(ips) => Resolution::Ips(ips),
                        Err(error) => Resolution::Failed(error),
                    }
                } else {
                    Resolution::Skipped
                };
                let facts = AddressFacts {
                    input: input.clone(),
                    tunnel,
                    resolution,
                    temps_managed_dns,
                    private,
                };
                let verdict = address_reachability(&facts, directs, deployed, environment_name);
                // DNS cannot tell for an address behind a CDN or proxy: ask it.
                let mut verdict = if super::forward_check::applies(&verdict, &facts.resolution) {
                    let probe = self
                        .probes
                        .forward(environment_id, &verdict.address, &key, mode)
                        .await;
                    super::forward_check::judged(verdict, probe)
                } else {
                    verdict
                };
                // ADR 065 D10: a signed-in address is reachable only when
                // what answers there is its gate. Before the plain-HTTP
                // check, so a failed gate is what the address reports.
                if let Some((gate, team_domain)) = gate {
                    if verdict.audience == Audience::SignedIn
                        && verdict.state == super::model::ReachState::Reachable
                    {
                        let probe = self
                            .probes
                            .gate(
                                environment_id,
                                &verdict.address,
                                gate,
                                team_domain,
                                &key,
                                mode,
                            )
                            .await;
                        verdict = super::gate_check::judged(verdict, probe);
                    }
                }
                // ADR 070 D4: what a tunnel address answers on plain HTTP,
                // against what the user chose for it.
                if super::http_check::applies(&verdict) {
                    let probe = if super::http_check::wants_probe(policy) {
                        Some(
                            self.probes
                                .plain_http(environment_id, &verdict.address, mode)
                                .await,
                        )
                    } else {
                        None
                    };
                    verdict = super::http_check::judged(verdict, policy, probe);
                }
                (verdict, facts.resolution)
            }
        }))
        .await;
        self.judge_certificates(environment_id, judged, directs)
            .await
    }

    /// The last word on the addresses Temps serves over HTTPS itself:
    /// whether the certificate it answers with lets a visitor in
    /// ([`super::certificate_check`]). Read from what is stored, in one
    /// query, and only when some address is served that way. When it cannot
    /// be read, an address whose certificate would have been judged is one
    /// Temps cannot tell about just now: a database blip neither turns it
    /// not reachable nor ends an outage its certificate opened.
    async fn judge_certificates(
        &self,
        environment_id: i32,
        judged: Vec<(AddressReachability, Resolution)>,
        directs: &[DirectIngress],
    ) -> Vec<AddressReachability> {
        let unjudged = |judged: Vec<(AddressReachability, Resolution)>| {
            judged.into_iter().map(|(verdict, _)| verdict).collect()
        };
        if !certificate_check::served_by_temps(&judged) {
            return unjudged(judged);
        }
        let install = match self.certificate_install(environment_id).await {
            Ok(install) => install,
            Err(error) => {
                warn!(%error, "could not tell who ends TLS; certificates were not judged");
                return certificate_check::unread(judged, None, directs);
            }
        };
        let hosts: Vec<String> = judged
            .iter()
            .map(|(verdict, _)| verdict.address.clone())
            .collect();
        let db = self.deps.db.as_ref();
        let customs = certificate_check::custom_domains_judged(&judged, &install);
        let read = async {
            Ok::<_, sea_orm::DbErr>((
                certificate_check::stored_certificates(db, &hosts).await?,
                certificate_check::custom_domains_added(db, &customs).await?,
            ))
        };
        match read.await {
            Ok((rows, added)) => {
                certificate_check::judge_all(judged, &install, directs, &rows, &added, Utc::now())
            }
            Err(error) => {
                warn!(%error, "could not read the stored certificates; they were not judged");
                certificate_check::unread(judged, Some(&install), directs)
            }
        }
    }

    /// Who ends TLS on this install, and how the environment's generated
    /// hosts are served.
    async fn certificate_install(
        &self,
        environment_id: i32,
    ) -> Result<certificate_check::Install, ReachabilityError> {
        let settings = self.settings().await?;
        let external_tls = self.deps.config.external_tls_enabled().await?;
        let external_url = settings.external_url.as_deref();
        // Only an install that links its apps over plain HTTP has to ask
        // the environment whether it redirects to HTTPS all the same.
        let generated_links_https = certificate_check::generated_hosts_use_https(external_url);
        let force_https = if generated_links_https {
            None
        } else {
            environments::Entity::find_by_id(environment_id)
                .select_only()
                .column(environments::Column::ForceHttps)
                .into_tuple::<Option<bool>>()
                .one(self.deps.db.as_ref())
                .await?
                .flatten()
        };
        Ok(certificate_check::Install {
            external_tls,
            on_demand: settings.on_demand_zone().ok(),
            generated: certificate_check::generated_hosts(external_url, force_https),
            generated_links_https,
        })
    }

    /// The recorded HTTPS-only choice of each of `hosts` that has one
    /// (ADR 070).
    pub(super) async fn http_policies(&self, hosts: &[String]) -> HashMap<String, HttpPolicy> {
        project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.is_in(hosts.iter().cloned()))
            .all(self.deps.db.as_ref())
            .await
            .unwrap_or_else(|e| {
                // Read as never chosen: the check then only adds a gentle
                // note, and a plan offers HTTPS only, the default.
                warn!("could not read the HTTPS-only choices of {hosts:?}: {e}");
                Vec::new()
            })
            .into_iter()
            .filter_map(|row| {
                let policy = row.http_policy.as_deref().and_then(HttpPolicy::parse)?;
                Some((row.domain, policy))
            })
            .collect()
    }

    /// The gate of each of `hosts` that is a signed-in address, with the
    /// team domain of the Access account an Access address is bound to.
    async fn signed_in_gates(
        &self,
        hosts: &[String],
    ) -> HashMap<String, (GateKind, Option<String>)> {
        let db = self.deps.db.as_ref();
        let mut gates = HashMap::new();
        let mut bound: HashMap<String, i32> = HashMap::new();
        // Environment domains may be stored as the label under the preview
        // domain; `gather` expands them, so look up both forms and key each
        // gate by the address `judge` asks about.
        let preview_domain = self
            .settings()
            .await
            .map(|settings| settings.preview_domain)
            .unwrap_or_default();
        let environment_names = names_with_preview_labels(hosts, &preview_domain);
        match project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.is_in(hosts.to_vec()))
            .filter(
                project_custom_domains::Column::Audience.eq(temps_entities::audience::SIGNED_IN),
            )
            .all(db)
            .await
        {
            Ok(rows) => {
                for row in rows {
                    let gate = row.gate.as_deref().map(GateKind::parse).unwrap_or_default();
                    if let Some(provider_id) = row.gate_access_provider_id {
                        bound.insert(row.domain.clone(), provider_id);
                    }
                    gates.insert(row.domain, (gate, None));
                }
            }
            Err(error) => warn!(%error, "could not read the gates of signed-in custom domains"),
        }
        match environment_domains::Entity::find()
            .filter(environment_domains::Column::Domain.is_in(environment_names))
            .filter(environment_domains::Column::Audience.eq(temps_entities::audience::SIGNED_IN))
            .all(db)
            .await
        {
            Ok(rows) => {
                for row in rows {
                    let host = expand_environment_domain(&row.domain, &preview_domain);
                    let gate = row.gate.as_deref().map(GateKind::parse).unwrap_or_default();
                    if let Some(provider_id) = row.gate_access_provider_id {
                        bound.insert(host.clone(), provider_id);
                    }
                    gates.insert(host, (gate, None));
                }
            }
            Err(error) => {
                warn!(%error, "could not read the gates of signed-in environment domains")
            }
        }
        if !bound.is_empty() {
            let ids: BTreeSet<i32> = bound.values().copied().collect();
            match temps_entities::cloudflare_access_providers::Entity::find()
                .filter(temps_entities::cloudflare_access_providers::Column::Id.is_in(ids))
                .all(db)
                .await
            {
                Ok(providers) => {
                    let teams: HashMap<i32, String> = providers
                        .into_iter()
                        .map(|p| (p.id, p.team_domain))
                        .collect();
                    for (host, provider_id) in bound {
                        if let Some(entry) = gates.get_mut(&host) {
                            entry.1 = teams.get(&provider_id).cloned();
                        }
                    }
                }
                Err(error) => {
                    warn!(%error, "could not read the Access accounts of signed-in addresses")
                }
            }
        }
        gates
    }

    // ----- D3 ----------------------------------------------------------

    pub async fn environment(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<EnvironmentReachability, ReachabilityError> {
        let scope = self.scope(project_id, environment_id).await?;
        let settings = self.settings().await?;
        let gathered = self
            .gather(&scope.project, &scope.environment, &settings.preview_domain)
            .await?;
        let directs = self.directs(&settings).await;
        let addresses = self
            .judge(
                environment_id,
                &gathered.addresses,
                &directs,
                gathered.deployed,
                &scope.environment.name,
                ProbeMode::Cached,
            )
            .await;
        let state = overall_state(&addresses);
        let plan = if state == super::model::ReachState::Reachable {
            None
        } else {
            let facts = self
                .plan_facts(
                    &scope,
                    &gathered,
                    directs,
                    Audience::Public,
                    GateKind::default(),
                    None,
                    Vec::new(),
                )
                .await?;
            Some(plan(&facts, &self.providers))
        };
        Ok(EnvironmentReachability {
            project_id,
            environment_id,
            primary_address: super::addresses::primary_address(&addresses),
            environment_name: scope.environment.name.clone(),
            deployed: gathered.deployed,
            summary: summary(
                &addresses,
                gathered.deployed,
                &scope.environment.name,
                &gathered.running_on,
            ),
            running_on: gathered.running_on,
            state,
            addresses,
            plan,
        })
    }

    /// ADR 069 D3: per audience, whether the planner can offer the
    /// environment a way in before the user asks for an address. The
    /// facts are gathered once and planned once per audience; nothing is
    /// stored.
    pub async fn choices(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<ReachabilityChoices, ReachabilityError> {
        let scope = self.scope(project_id, environment_id).await?;
        let settings = self.settings().await?;
        let gathered = self
            .gather(&scope.project, &scope.environment, &settings.preview_domain)
            .await?;
        let directs = self.directs(&settings).await;
        let mut audiences = Vec::with_capacity(CHOICE_ORDER.len());
        for (audience, gate) in CHOICE_ORDER {
            let facts = self
                .plan_facts(
                    &scope,
                    &gathered,
                    directs.clone(),
                    audience,
                    gate,
                    None,
                    Vec::new(),
                )
                .await?;
            audiences.push(choice(&facts, &self.providers));
        }
        Ok(ReachabilityChoices {
            project_id,
            environment_id,
            environment_name: scope.environment.name.clone(),
            deployed: gathered.deployed,
            running_on: gathered.running_on,
            audiences,
        })
    }

    // ----- D4: plan -----------------------------------------------------

    // The audience and its two refinements, the gate (signed_in) and the
    // principals (tailnet_users), travel separately so each stays typed.
    #[allow(clippy::too_many_arguments)]
    async fn plan_facts(
        &self,
        scope: &Scope,
        gathered: &Gathered,
        directs: Vec<DirectIngress>,
        audience: Audience,
        gate: GateKind,
        requested: Option<String>,
        principals: Vec<temps_core::tailnet::TailnetPrincipal>,
    ) -> Result<PlanFacts, ReachabilityError> {
        let db = self.deps.db.as_ref();
        let mut hosts: Vec<String> = gathered
            .addresses
            .iter()
            .map(|a| a.address.clone())
            .collect();
        if let Some(requested) = requested
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        {
            hosts.push(requested.to_string());
        }
        let tunnel_facts = self.deps.connectors.tunnel_facts(&hosts).await?;
        let served = tunnel_facts.served;
        let providers = self
            .deps
            .dns_providers
            .list_active()
            .await
            .map_err(IngressError::from)?;
        let mut zones = Vec::new();
        for provider in &providers {
            let managed = self
                .deps
                .dns_providers
                .list_managed_domains(provider.id)
                .await
                .map_err(IngressError::from)?;
            zones.extend(managed.into_iter().map(|z| ZoneFact {
                provider_id: provider.id,
                provider_name: provider.name.clone(),
                provider_type: provider.provider_type.clone(),
                domain: z.domain.trim_end_matches('.').to_ascii_lowercase(),
                verified: z.verified,
                auto_manage: z.auto_manage,
                proxied_by_default: z.proxied_by_default,
                record_scope: temps_dns::RecordScope::from_stored(provider.record_scope.as_deref()),
            }));
        }
        let cloudflare_accounts = providers
            .iter()
            .filter(|p| p.provider_type == "cloudflare")
            .map(|p| NamedId {
                id: p.id,
                name: p.name.clone(),
            })
            .collect();
        let workers = nodes::Entity::find()
            .filter(nodes::Column::Role.eq("worker"))
            .filter(nodes::Column::Status.eq("active"))
            .order_by_asc(nodes::Column::Id)
            .all(db)
            .await?;
        let ingress_rows = node_public_ingress::Entity::find()
            .filter(node_public_ingress::Column::NodeId.is_in(workers.iter().map(|w| w.id)))
            .all(db)
            .await?;
        let modes: HashMap<i32, Option<String>> = ingress_rows
            .iter()
            .map(|row| (row.node_id, row.mode.clone()))
            .collect();
        // ADR 065 D6: the agents that check who a tailnet visitor is.
        let identity_workers: Vec<String> = workers
            .iter()
            .filter(|worker| {
                temps_routes::route_sync::reports_capability(
                    ingress_rows.iter().find(|r| r.node_id == worker.id),
                    temps_core::tailnet::CAPABILITY_TAILNET_IDENTITY,
                )
            })
            .map(|worker| worker.name.clone())
            .collect();
        // ADR 064 D5: workers whose owner put them in private mode.
        let private_workers: Vec<PrivateWorkerFact> = workers
            .iter()
            .filter_map(|worker| {
                let row = ingress_rows.iter().find(|r| r.node_id == worker.id)?;
                (row.mode.as_deref() == Some("private"))
                    .then(|| private_worker_fact(worker.id, &worker.name, row))
            })
            .collect();
        // ADR 065 D2: workers that report their tailscaled, and the Serve
        // entries declared on them.
        let now = Utc::now();
        let tailnet_workers: Vec<TailnetWorkerFact> = workers
            .iter()
            .filter_map(|worker| {
                let row = ingress_rows.iter().find(|r| r.node_id == worker.id)?;
                let (report, minutes_ago) = tailscale_report_of(row, now)?;
                let private = private_worker_fact(worker.id, &worker.name, row);
                Some(TailnetWorkerFact {
                    id: worker.id,
                    name: worker.name.clone(),
                    report,
                    minutes_ago,
                    listener_on_tailscale: private
                        .listener
                        .filter(|_| private.tailscale && row.mode.as_deref() == Some("private")),
                })
            })
            .collect();
        let serve_entries: Vec<ServeEntryFact> = if tailnet_workers.is_empty() {
            Vec::new()
        } else {
            tailnet_serve_entries::Entity::find()
                .filter(
                    tailnet_serve_entries::Column::NodeId
                        .is_in(tailnet_workers.iter().map(|w| w.id)),
                )
                .order_by_asc(tailnet_serve_entries::Column::Id)
                .all(db)
                .await?
                .into_iter()
                .map(|e| ServeEntryFact {
                    node_id: e.node_id,
                    hostname: e.hostname,
                    removing: e.state == tailnet_serve_entries::STATE_REMOVING,
                    via: e.private_via,
                    service: e.service_name,
                })
                .collect()
        };
        let suggested_private_worker = gathered
            .running_on
            .iter()
            .find(|name| workers.iter().any(|w| &w.name == *name))
            .cloned()
            .or_else(|| workers.first().map(|w| w.name.clone()));
        let private_ranges = gathered
            .addresses
            .iter()
            .filter_map(|a| Some((a.address.clone(), a.private.as_ref()?.range.clone())))
            .collect();
        let mut tunnel_workers = Vec::new();
        let mut workers_refusing = Vec::new();
        let mut worker_modes: Vec<(i32, Option<String>)> = workers
            .iter()
            .map(|w| (w.id, modes.get(&w.id).cloned().flatten()))
            .collect();
        worker_modes.sort();
        for worker in workers {
            // Agents that report no mode predate the rule and are accepted.
            match modes.get(&worker.id).cloned().flatten().as_deref() {
                None | Some("delegated") => tunnel_workers.push(NamedId {
                    id: worker.id,
                    name: worker.name,
                }),
                Some(_) => workers_refusing.push(worker.name),
            }
        }
        let attached_here: Vec<String> = gathered
            .addresses
            .iter()
            .map(|a| a.address.clone())
            .collect();
        // ADR 070: a re-run offers the HTTPS-only choice the address keeps.
        let http_policies = {
            let mut hosts = attached_here.clone();
            hosts.extend(requested.iter().cloned());
            self.http_policies(&hosts).await
        };
        let taken_elsewhere = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::EnvironmentId.ne(scope.environment.id))
            .all(db)
            .await?
            .into_iter()
            .map(|d| d.domain.trim_end_matches('.').to_ascii_lowercase())
            .collect();
        let private_rule = private_rule(db, scope.project.id, scope.environment.id).await?;
        let audiences = gathered
            .addresses
            .iter()
            .map(|a| (a.address.clone(), a.audience))
            .collect();
        let mut intents = tunnel_facts.intents;
        // ADR 065 D2: the Tailscale credential matters only where a worker
        // lets Temps use its tailscaled.
        let tailscale_credential = if tailnet_workers.iter().any(|w| w.report.consent) {
            self.tailnet.credential_fact(&self.deps.connectors).await
        } else {
            None
        };
        let install_id = if tailnet_workers.iter().any(|w| w.report.consent) {
            self.deps
                .records
                .instance_id()
                .await
                .map_err(|e| ReachabilityError::InstallId(e.to_string()))?
        } else {
            String::new()
        };
        let served_by_workers = attached_here.iter().any(|a| served.contains(a));
        // ADR-115 D6: what the control plane runs, node 0 serves privately,
        // once the operator allowed it; no worker can.
        let mut private_workers = private_workers;
        if audience.is_private()
            && gathered.deployed
            && !gathered.some_on_workers
            && !served_by_workers
        {
            private_workers = self
                .control_plane_private_fact()
                .await?
                .into_iter()
                .collect();
        }
        // Only a public or signed-in plan for an environment the control
        // plane serves alone is stopped by the control plane having no
        // public address, so only then is it said what its hosts resolve to.
        let (control_plane, control_plane_refusal) =
            if matches!(audience, Audience::Public | Audience::SignedIn)
                && gathered.deployed
                && !served_by_workers
                && !directs.iter().any(|d| d.node_id.is_none())
            {
                let settings = self.settings().await?;
                let refusal = match self.control_plane_origin(&settings).await {
                    ControlPlaneOrigin::Refused(why) => Some(why),
                    ControlPlaneOrigin::Address { .. } | ControlPlaneOrigin::Unknown => None,
                };
                (Some(control_plane_hosts(&settings).await), refusal)
            } else {
                (None, None)
            };
        // ADR-107 D5: whether a new tunnel can run on the control plane.
        let control_plane_tunnel_refusal = self
            .deps
            .connectors
            .control_plane_tunnels()
            .err()
            .map(|refusal| refusal.to_string());
        let facts = PlanFacts {
            control_plane_tunnels: control_plane_tunnel_refusal.is_none(),
            control_plane_tunnel_refusal,
            intents: HashMap::new(),
            choices: tunnel_facts.choices,
            private_rule,
            audiences,
            service_addresses: gathered.service_addresses.clone(),
            worker_modes,
            audience,
            project_slug: scope.project.slug.clone(),
            environment_slug: scope.environment.slug.clone(),
            environment_name: scope.environment.name.clone(),
            deployed: gathered.deployed,
            requested,
            served_by_workers,
            on_workers: gathered.on_workers,
            some_on_workers: gathered.some_on_workers,
            attached_here,
            taken_elsewhere,
            platform_hosts: {
                let settings = self.settings().await?;
                settings
                    .console_hostname()
                    .into_iter()
                    .chain(settings.public_ingress_hostname())
                    .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
                    .collect()
            },
            tunnels: tunnel_facts.tunnels,
            zones,
            cloudflare_accounts,
            directs,
            control_plane_hosts: control_plane,
            control_plane_refusal,
            tunnel_workers,
            workers_refusing,
            dns_records: Vec::new(),
            private_workers,
            suggested_private_worker,
            private_ranges,
            password_protected: password_protected(&scope.project, &scope.environment),
            gate,
            access_providers: Vec::new(),
            tailnet_workers,
            serve_entries,
            tailscale_credential,
            service_seen: None,
            install_id,
            principals: if audience == Audience::TailnetUsers {
                principals
            } else {
                Vec::new()
            },
            principals_now: Vec::new(),
            identity_workers,
            environment_host_label: Some(self.environment_host_label(scope).await?),
            http_policies,
        };
        let mut dns_records = Vec::new();
        let mut access_providers = Vec::new();
        let mut service_seen = None;
        let mut principals_now = Vec::new();
        // The suggested address is known only now; D9 decides it too.
        if let Ok(Some(address)) = address_for_audience(&facts, &self.providers) {
            // ADR 065 D6: who it admits now, which the plan is held to.
            if let Some(binding) = gathered
                .addresses
                .iter()
                .find(|a| a.address == address && a.audience == Audience::TailnetUsers)
                .and_then(|a| a.private.as_ref())
            {
                principals_now = super::principals::load(db, &binding.address_id).await?;
            }
            // What a run would change is shown, and held to (D4).
            let ops = self.ops(None, None);
            for (host, record_type) in records_to_read(&facts, &address) {
                let seen = match ops.read_dns_record(&host, &record_type).await {
                    Ok(None) => PlannedRecord::Absent,
                    Ok(Some(record)) => PlannedRecord::Present { record },
                    Err(error) => {
                        warn!(%host, %error, "could not read a DNS record to plan with");
                        PlannedRecord::Unknown
                    }
                };
                dns_records.push((host, record_type, seen));
            }
            // ADR 065 D9: the Access apps already protecting the address.
            if audience == Audience::SignedIn && gate == GateKind::CloudflareAccess {
                access_providers = self.access_facts(&address).await?;
            }
            if !intents.contains_key(&address) {
                let more = self
                    .deps
                    .connectors
                    .tunnel_facts(std::slice::from_ref(&address))
                    .await?;
                intents.extend(more.intents);
            }
            // ADR 065 D4: the plan reads the Service name first, and holds
            // the run to what it found.
            if let Some(seen) = self
                .tailnet
                .service_seen(&self.deps.connectors, &facts, &address)
                .await
            {
                service_seen = Some(seen);
            }
        }
        Ok(PlanFacts {
            intents,
            dns_records,
            access_providers,
            service_seen,
            principals_now,
            ..facts
        })
    }

    /// The label a tunnel's environment hosts give `scope`'s environment
    /// (ADR 068 D3).
    async fn environment_host_label(&self, scope: &Scope) -> Result<String, ReachabilityError> {
        let settings = self.settings().await?;
        Ok(super::environment_hosts::environment_host_label(
            &scope.project.slug,
            &scope.environment,
            settings.production_hostname_template.as_deref(),
        ))
    }

    /// Every saved Access token, with its apps covering `host`.
    async fn access_facts(&self, host: &str) -> Result<Vec<AccessProviderFact>, ReachabilityError> {
        let providers = self
            .deps
            .access
            .names()
            .await
            .map_err(|e| ReachabilityError::Validation(e.to_string()))?;
        let mut facts = Vec::with_capacity(providers.len());
        for (id, name, _) in providers {
            let covering = self.deps.access.covering_apps(id, host).await;
            if let Err(error) = &covering {
                warn!(provider_id = id, %host, %error, "could not read Access applications to plan with");
            }
            facts.push(AccessProviderFact { id, name, covering });
        }
        Ok(facts)
    }

    async fn facts_for(
        &self,
        scope: &Scope,
        audience: Audience,
        gate: GateKind,
        requested: Option<String>,
        principals: Vec<temps_core::tailnet::TailnetPrincipal>,
    ) -> Result<(PlanFacts, temps_config::AppSettings), ReachabilityError> {
        let settings = self.settings().await?;
        let gathered = self
            .gather(&scope.project, &scope.environment, &settings.preview_domain)
            .await?;
        let directs = self.directs(&settings).await;
        let facts = self
            .plan_facts(
                scope, &gathered, directs, audience, gate, requested, principals,
            )
            .await?;
        Ok((facts, settings))
    }

    /// Plan `facts` and store the plan so `apply` can hold it to them.
    async fn store_plan(
        &self,
        scope: &Scope,
        facts: &PlanFacts,
        user_id: Option<i32>,
    ) -> Result<ReachabilityPlan, ReachabilityError> {
        let mut planned = plan(facts, &self.providers);
        let address = address_for_audience(facts, &self.providers).ok().flatten();
        let print = fingerprint(facts, address.as_deref());
        let id = uuid::Uuid::new_v4().to_string();
        let now = Utc::now();
        let expires_at = now + PLAN_TTL;
        planned.plan_id = Some(id.clone());
        planned.fingerprint = Some(print.clone());
        planned.expires_at = Some(expires_at);
        reachability_plans::ActiveModel {
            id: Set(id),
            project_id: Set(scope.project.id),
            environment_id: Set(scope.environment.id),
            audience: Set(planned.audience.as_str().to_string()),
            address: Set(address),
            fingerprint: Set(print),
            plan: Set(serde_json::to_value(&planned).unwrap_or(Value::Null)),
            created_by: Set(user_id),
            created_at: Set(now),
            expires_at: Set(expires_at),
            used_at: Set(None),
        }
        .insert(self.deps.db.as_ref())
        .await?;
        Ok(planned)
    }

    /// The plan for the request, stored for [`PLAN_TTL`].
    pub async fn plan(
        &self,
        project_id: i32,
        environment_id: i32,
        request: PlanRequest,
        user_id: Option<i32>,
    ) -> Result<ReachabilityPlan, ReachabilityError> {
        let scope = self.scope(project_id, environment_id).await?;
        let gate =
            match request.gate.unwrap_or_default() {
                GateKind::Unsupported => return Err(ReachabilityError::Validation(
                    "That gate is not one this version of Temps can put in front of an address."
                        .into(),
                )),
                gate => gate,
            };
        // ADR 065 D6: who a `tailnet_users` address admits, checked and
        // lower-cased before anything is planned with it.
        let principals = if request.audience == Audience::TailnetUsers {
            temps_core::tailnet::normalize_principals(&request.principals)
                .map_err(ReachabilityError::Validation)?
        } else {
            Vec::new()
        };
        let (facts, _) = self
            .facts_for(&scope, request.audience, gate, request.address, principals)
            .await?;
        self.store_plan(&scope, &facts, user_id).await
    }

    async fn stale(
        &self,
        scope: &Scope,
        facts: &PlanFacts,
        user_id: Option<i32>,
        reason: &str,
    ) -> ReachabilityError {
        match self.store_plan(scope, facts, user_id).await {
            Ok(plan) => ReachabilityError::Stale {
                reason: format!("{reason} Nothing was changed; review the new plan."),
                plan: Box::new(plan),
            },
            Err(error) => error,
        }
    }

    // ----- D4: apply ----------------------------------------------------

    /// Start a run of a stored plan's option; it continues in the
    /// background. Nothing is created when the plan no longer holds.
    pub async fn apply(
        &self,
        project_id: i32,
        environment_id: i32,
        request: ApplyRequest,
        user_id: Option<i32>,
        user_email: Option<String>,
    ) -> Result<RunView, ReachabilityError> {
        let scope = self.scope(project_id, environment_id).await?;
        let db = self.deps.db.as_ref();
        let text = |key: &str| {
            request
                .answers
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        };
        let stored = reachability_plans::Entity::find_by_id(request.plan_id.clone())
            .filter(reachability_plans::Column::ProjectId.eq(project_id))
            .filter(reachability_plans::Column::EnvironmentId.eq(environment_id))
            .one(db)
            .await?;
        let answered = text(FIELD_ADDRESS);
        let requested = answered
            .clone()
            .or_else(|| stored.as_ref().and_then(|p| p.address.clone()));
        let audience = stored
            .as_ref()
            .map(|p| Audience::parse(&p.audience))
            .unwrap_or_default();
        let gate = stored.as_ref().map(planned_gate).unwrap_or_default();
        // ADR 065 D6: the list the plan was made for, and only that one.
        let principals = stored
            .as_ref()
            .and_then(|p| serde_json::from_value::<ReachabilityPlan>(p.plan.clone()).ok())
            .map(|p| p.principals)
            .unwrap_or_default();
        let (facts, settings) = self
            .facts_for(&scope, audience, gate, requested, principals)
            .await?;
        let address = match address_for_audience(&facts, &self.providers) {
            Ok(Some(address)) => address,
            Ok(None) => {
                return Err(ReachabilityError::Validation(
                    "Enter the address to make reachable.".into(),
                ))
            }
            Err(error) => return Err(ReachabilityError::Validation(error)),
        };
        let Some(stored) = stored else {
            return Err(self
                .stale(
                    &scope,
                    &facts,
                    user_id,
                    "That plan does not exist for this environment.",
                )
                .await);
        };
        if stored.used_at.is_some() {
            return Err(self
                .stale(&scope, &facts, user_id, "That plan was already applied.")
                .await);
        }
        if stored.expires_at < Utc::now() {
            return Err(self
                .stale(
                    &scope,
                    &facts,
                    user_id,
                    "That plan is more than 15 minutes old.",
                )
                .await);
        }
        if stored
            .address
            .as_deref()
            .is_some_and(|planned| planned != address)
        {
            return Err(self
                .stale(
                    &scope,
                    &facts,
                    user_id,
                    &format!(
                        "The plan was for {}, not {address}.",
                        stored.address.clone().unwrap_or_default()
                    ),
                )
                .await);
        }
        if fingerprint(&facts, Some(&address)) != stored.fingerprint {
            return Err(self
                .stale(
                    &scope,
                    &facts,
                    user_id,
                    "Something the plan depends on changed since it was made (addresses, DNS \
                     providers, tunnels, hostname choices, worker ingress, or a DNS record it \
                     would change, edited at your DNS provider).",
                )
                .await);
        }
        let planned: ReachabilityPlan =
            serde_json::from_value(stored.plan.clone()).map_err(|_| {
                ReachabilityError::Validation("That plan could not be read. Plan again.".into())
            })?;
        let Some(option) = planned.options.iter().find(|o| o.kind == request.option) else {
            return Err(ReachabilityError::Validation(match &planned.blocked {
                Some(blocked) => blocked.reason.clone(),
                None => format!(
                    "That way in is not one this plan offers for {address}. Pick one of its \
                     options."
                ),
            }));
        };
        if let (Some(confirmation), false) = (&option.confirmation, request.confirmed) {
            return Err(ReachabilityError::Validation(format!(
                "Confirm this change first: {confirmation}"
            )));
        }
        if let Some(rule) = &facts.private_rule {
            if option.way_in.starts_with("tunnel") {
                return Err(ReachabilityError::Validation(format!(
                    "{} The rule is {}.",
                    private_allow_list_message(
                        &option.way_in.replace("tunnel:", "tunnel "),
                        &rule.cidr,
                        &address
                    ),
                    rule.rule
                )));
            }
        }

        let mut input = RunInput {
            run_id: 0,
            project_id,
            environment_id,
            environment_name: scope.environment.name.clone(),
            option: option.kind,
            address: address.clone(),
            steps: option.steps.clone(),
            tunnel: None,
            new_tunnel: None,
            route_confirmed: option.confirmation.is_some() && request.confirmed,
            // The fingerprint above proved the choices are as planned.
            planned_choice: Some(PreviousChoice::from_choice(
                facts
                    .choices
                    .iter()
                    .find(|(host, _)| *host == address)
                    .map(|(_, choice)| *choice),
            )),
            token: None,
            direct: None,
            direct_on_worker: Some(false),
            dns_before: PlannedRecord::Absent,
            certificate_challenge: None,
            dns_proxied: None,
            audience: None,
            access: None,
            serve: None,
            tailscale_service: None,
            tailscale_credential: None,
            acme_email: settings
                .letsencrypt
                .email
                .clone()
                .filter(|e| !e.trim().is_empty())
                .or(user_email),
            http_policy: None,
        };
        // ADR 070 D1: the rules the chosen policy wants, and nothing when
        // the user chose to also answer plain HTTP.
        if let Some(policy) = chosen_http_policy(option, text(FIELD_HTTP_POLICY).as_deref())
            .map_err(ReachabilityError::Validation)?
        {
            place_http_policy_steps(&mut input.steps, &address, policy);
            input.http_policy = Some(policy);
        }
        match option.kind {
            PlanOptionKind::ExistingTunnel => {
                let route = tunnel_route(&facts, &address).ok_or_else(|| {
                    ReachabilityError::Conflict(format!("No tunnel can carry {address} any more."))
                })?;
                input.tunnel = Some(NamedId {
                    id: route.tunnel.id,
                    name: route.tunnel.name.clone(),
                });
            }
            PlanOptionKind::NewTunnel | PlanOptionKind::NewTunnelWithToken => {
                let worker = super::plan::new_tunnel_node(&facts).ok_or_else(|| {
                    ReachabilityError::Conflict(
                        "Neither a worker nor the control plane can run a tunnel.".into(),
                    )
                })?;
                let covering_zone =
                    zone_for(&address, &facts.zones).filter(|z| z.provider_type == "cloudflare");
                let zone = covering_zone
                    .map(|z| z.domain.clone())
                    .unwrap_or_else(|| guess_zone(&address));
                let provider_id = if option.kind == PlanOptionKind::NewTunnelWithToken {
                    let token = text(FIELD_TOKEN).ok_or_else(|| {
                        ReachabilityError::Validation("Paste the Cloudflare API token.".into())
                    })?;
                    // D8: nothing starts until the token has all three
                    // permissions, for this zone only.
                    let checked = check_token(&self.http, &token, Some(&zone)).await;
                    if let Some(refusal) = checked.refusal() {
                        return Err(ReachabilityError::Validation(refusal));
                    }
                    input.token = Some(token);
                    None
                } else {
                    let chosen = request
                        .answers
                        .get(FIELD_DNS_PROVIDER)
                        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()))
                        .and_then(|id| i32::try_from(id).ok());
                    let id = chosen
                        .or(covering_zone.map(|z| z.provider_id))
                        .or(match facts.cloudflare_accounts.as_slice() {
                            [only] => Some(only.id),
                            _ => None,
                        })
                        .ok_or_else(|| {
                            ReachabilityError::Validation("Pick the Cloudflare account.".into())
                        })?;
                    if !facts.cloudflare_accounts.iter().any(|a| a.id == id) {
                        return Err(ReachabilityError::Validation(format!(
                            "DNS provider {id} is not an active Cloudflare account."
                        )));
                    }
                    // D8 for a saved token: a DNS-only one cannot create the
                    // tunnel, and this option has no field for another, so
                    // refuse before anything starts rather than fail at
                    // Cloudflare halfway through the run.
                    let provider = self
                        .deps
                        .dns_providers
                        .get(id)
                        .await
                        .map_err(IngressError::from)?;
                    let credentials = self
                        .deps
                        .dns_providers
                        .cloudflare_credentials(&provider)
                        .map_err(IngressError::from)?;
                    let checked =
                        check_token(&self.http, &credentials.api_token, Some(&zone)).await;
                    if let Some(refusal) = checked.saved_token_tunnel_refusal(&provider.name) {
                        info!(
                            dns_provider_id = id,
                            %zone,
                            "refused a new tunnel: the saved Cloudflare token lacks the tunnel permission"
                        );
                        return Err(ReachabilityError::Validation(refusal));
                    }
                    Some(id)
                };
                let domain = tunnel_domain_for(&address, &zone);
                // Every name in use, a tunnel being removed's too: a run
                // never reuses one (ADR 064 D4).
                let taken: Vec<String> = ingress_connectors::Entity::find()
                    .all(db)
                    .await?
                    .into_iter()
                    .map(|c| c.name)
                    .collect();
                input.new_tunnel = Some(NewTunnel {
                    provider_id,
                    provider_name: self.unused_provider_name(&zone).await?,
                    name: unique_tunnel_name(&domain, &taken),
                    zone,
                    domain,
                    worker,
                });
            }
            PlanOptionKind::PrivateWorker => {
                let (worker, ip) = private_worker(&facts).ok_or_else(|| {
                    ReachabilityError::Conflict(
                        "No worker's private listener is running any more.".into(),
                    )
                })?;
                let range = worker.range(ip).ok_or_else(|| {
                    ReachabilityError::Conflict(format!(
                        "{}'s listener {ip} is not a private address.",
                        worker.name
                    ))
                })?;
                input.direct = Some((worker.name.clone(), ip));
                input.direct_on_worker = Some(worker.id != temps_core::CONTROL_PLANE_NODE_ID);
                input.dns_before = planned_record(&facts, &address, record_type_of(ip));
                // No CA can reach a private listener: DNS-01 only.
                input.certificate_challenge = Some("dns-01".to_string());
                input.audience = Some((
                    AddressAudience {
                        audience: facts.audience,
                        network_range: Some(range),
                        private_node_id: Some(worker.id),
                        private_listener: Some(ip.to_string()),
                        private_via: None,
                        private_service: None,
                        principals: facts.principals.clone(),
                        ..AddressAudience::default()
                    },
                    self.current_audience(&address).await?,
                ));
            }
            PlanOptionKind::TailscaleServe => {
                // ADR 065 D1: the worker whose own name the address is.
                let worker = facts
                    .tailnet_workers
                    .iter()
                    .find(|w| w.report.dns_name.as_deref() == Some(address.as_str()))
                    .ok_or_else(|| {
                        ReachabilityError::Conflict(format!(
                            "No worker's tailnet name is {address} any more."
                        ))
                    })?;
                input.serve = Some(ServeTarget {
                    node_id: worker.id,
                    node_name: worker.name.clone(),
                    via: via::TAILSCALE_SERVE.to_string(),
                    service: None,
                    tailnet: worker.report.tailnet.clone(),
                });
                input.audience = Some((
                    AddressAudience {
                        audience: facts.audience,
                        network_range: None,
                        private_node_id: Some(worker.id),
                        private_listener: None,
                        private_via: Some(via::TAILSCALE_SERVE.to_string()),
                        private_service: None,
                        principals: facts.principals.clone(),
                        ..AddressAudience::default()
                    },
                    self.current_audience(&address).await?,
                ));
            }
            PlanOptionKind::TailscaleService | PlanOptionKind::TailscaleServiceWithCredential => {
                // ADR 065 D1, D4: the Service the address names, on a worker
                // that can host it now.
                let choice = Tailnet::service_host(&facts, &address)?;
                let (service, tailnet, worker) = (choice.service, choice.tailnet, choice.worker);
                let credential_name =
                    if option.kind == PlanOptionKind::TailscaleServiceWithCredential {
                        let credential = self.tailnet.pasted_credential(text, false).await?;
                        input.tailscale_credential = Some(credential);
                        self.unused_credential_name().await?
                    } else {
                        String::new()
                    };
                self.tailnet
                    .check_worker(
                        &self.deps.connectors,
                        input.tailscale_credential.as_ref(),
                        worker,
                        &service,
                    )
                    .await?;
                let seen = match &facts.service_seen {
                    Some((name, ServiceSeen::Found(definition))) if *name == service => {
                        Some(definition.clone())
                    }
                    _ => None,
                };
                input.tailscale_service = Some(ServicePlan {
                    name: service.clone(),
                    tailnet: tailnet.clone(),
                    tag: choice.tag,
                    install_id: facts.install_id.clone(),
                    seen,
                    credential_name,
                });
                input.serve = Some(ServeTarget {
                    node_id: worker.id,
                    node_name: worker.name.clone(),
                    via: via::TAILSCALE_SERVICE.to_string(),
                    service: Some(service.clone()),
                    tailnet: Some(tailnet),
                });
                input.audience = Some((
                    AddressAudience {
                        audience: facts.audience,
                        network_range: None,
                        private_node_id: Some(worker.id),
                        private_listener: None,
                        private_via: Some(via::TAILSCALE_SERVICE.to_string()),
                        private_service: Some(service),
                        principals: facts.principals.clone(),
                        ..AddressAudience::default()
                    },
                    self.current_audience(&address).await?,
                ));
            }
            PlanOptionKind::DirectManagedDns | PlanOptionKind::DirectManualDns => {
                let direct = direct_for(&facts, option.kind).ok_or_else(|| {
                    ReachabilityError::Conflict(
                        if option.kind == PlanOptionKind::DirectManagedDns {
                            "No direct ingress has a public address any more.".into()
                        } else {
                            "No direct ingress takes port 80 any more.".into()
                        },
                    )
                })?;
                input.direct = Some((direct.name.clone(), direct.ips[0]));
                input.direct_on_worker = Some(direct.node_id.is_some());
                input.dns_before = planned_record(&facts, &address, record_type_of(direct.ips[0]));
                if option.kind == PlanOptionKind::DirectManagedDns {
                    // The zone's DNS provider writes the challenge: no port
                    // 80, and a proxied record is fine.
                    input.certificate_challenge = Some("dns-01".to_string());
                    // The record is served as the user chose, else as the
                    // plan said: the zone's proxy default where its
                    // provider can proxy the host (ADR 031).
                    input.dns_proxied = chosen_dns_proxy(option, text(FIELD_DNS_PROXY).as_deref())
                        .map_err(ReachabilityError::Validation)?;
                    if let (Some(zone), Some(proxied)) =
                        (zone_for(&address, &facts.zones), input.dns_proxied)
                    {
                        place_dns_proxy_note(&mut input.steps, zone, &address, proxied);
                    }
                }
            }
            PlanOptionKind::TunnelEnvironmentHosts => {
                let tunnel = environment_hosts_tunnel(&facts, &address).ok_or_else(|| {
                    ReachabilityError::Conflict(format!(
                        "No tunnel can give {} the address {address} any more.",
                        scope.environment.name
                    ))
                })?;
                input.tunnel = Some(NamedId {
                    id: tunnel.id,
                    name: tunnel.name.clone(),
                });
            }
        }

        // ADR 065 D7: a signed-in plan sets the gate (and who may sign in)
        // right after attaching, before anything publishes the address.
        if audience == Audience::SignedIn && gate == GateKind::CloudflareAccess {
            // ADR 065 D9: the app in front of it is used as found or
            // created first, and only a tunnel carries it.
            if !option.way_in.starts_with("tunnel") {
                return Err(ReachabilityError::Validation(
                    ACCESS_TUNNEL_ONLY.to_string(),
                ));
            }
            input.access = Some(self.access_run(&facts, &address, &request.answers).await?);
            input.audience = Some((
                AddressAudience::signed_in(GateKind::CloudflareAccess, None),
                self.current_audience(&address).await?,
            ));
        } else if audience == Audience::SignedIn {
            let allow = self.gate_allow(&request.answers).await?;
            input.audience = Some((
                AddressAudience::signed_in(GateKind::Temps, allow),
                self.current_audience(&address).await?,
            ));
        }

        // B5: an option that turns a private address public says so in a
        // SetAudience step, and puts the private one back on undo.
        if input.audience.is_none() && option.steps.iter().any(|s| s.kind == StepKind::SetAudience)
        {
            input.audience = Some((
                AddressAudience::public(),
                self.current_audience(&address).await?,
            ));
        }

        let claim = self.claim(environment_id, &scope.environment.name).await?;
        // The plan is used once: a second apply of it gets a new plan.
        let used = reachability_plans::Entity::update_many()
            .col_expr(
                reachability_plans::Column::UsedAt,
                sea_orm::sea_query::Expr::value(Utc::now()),
            )
            .filter(reachability_plans::Column::Id.eq(stored.id.clone()))
            .filter(reachability_plans::Column::UsedAt.is_null())
            .exec(db)
            .await;
        match used {
            Ok(done) if done.rows_affected == 1 => {}
            Ok(_) => {
                drop(claim);
                return Err(self
                    .stale(&scope, &facts, user_id, "That plan was already applied.")
                    .await);
            }
            Err(error) => return Err(error.into()),
        }
        let record = RunRecord::new(&input.steps);
        let now = Utc::now();
        let inserted = reachability_runs::ActiveModel {
            project_id: Set(Some(project_id)),
            environment_id: Set(Some(environment_id)),
            kind: Set("apply".to_string()),
            audience: Set(audience.as_str().to_string()),
            address: Set(Some(address.clone())),
            option: Set(option.kind.as_str().to_string()),
            plan_id: Set(Some(stored.id.clone())),
            state: Set(RunState::Running.as_str().to_string()),
            steps: Set(serde_json::to_value(&record.steps).unwrap_or(Value::Array(vec![]))),
            journal: Set(Value::Array(vec![])),
            context: Set(Value::Null),
            undo: Set(None),
            error: Set(None),
            live_url: Set(None),
            created_by: Set(user_id),
            created_at: Set(now),
            updated_at: Set(now),
            finished_at: Set(None),
            ..Default::default()
        }
        .insert(db)
        .await;
        let row = inserted?;
        input.run_id = row.id;
        // What a resume needs; the token is never part of it.
        let mut with_context: reachability_runs::ActiveModel = row.clone().into();
        with_context.context = Set(serde_json::to_value(&input).unwrap_or(Value::Null));
        let row = with_context.update(db).await?;
        info!(
            run_id = row.id,
            project_id,
            environment_id,
            option = option.kind.as_str(),
            "starting a reachability run"
        );
        let view = run_view(&row);
        self.spawn(claim, input, None);
        Ok(view)
    }

    /// The Access app a Cloudflare Access apply puts in front of `address`:
    /// the one covering it, used as found, else a new one in the account
    /// answered (or the only one), letting in who the answers say.
    async fn access_run(
        &self,
        facts: &PlanFacts,
        address: &str,
        answers: &std::collections::BTreeMap<String, Value>,
    ) -> Result<AccessRun, ReachabilityError> {
        match access_choice(facts) {
            AccessChoice::NoProvider => Err(ReachabilityError::Validation(
                "No Cloudflare Access token is saved any more. Add one, then plan again.".into(),
            )),
            AccessChoice::Unreadable { provider, error } => {
                Err(ReachabilityError::Validation(format!(
                    "Temps could not read the Access applications of {}: {error}",
                    provider.name
                )))
            }
            AccessChoice::Existing { provider, app } => Ok(AccessRun {
                provider_id: provider.id,
                existing: Some(app.clone()),
                name: app.name.clone(),
                policy: AccessPolicyAnswer::default(),
            }),
            AccessChoice::Create(providers) => {
                let chosen = answers
                    .get(FIELD_ACCESS_PROVIDER)
                    .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
                    .and_then(|id| i32::try_from(id).ok());
                let provider_id = match (chosen, providers.as_slice()) {
                    (Some(id), _) => providers
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| p.id)
                        .ok_or_else(|| {
                            ReachabilityError::Validation(format!(
                                "Cloudflare Access token {id} is not saved; pick one of the \
                                 saved tokens."
                            ))
                        })?,
                    (None, [only]) => only.id,
                    (None, _) => {
                        return Err(ReachabilityError::Validation(
                            "Pick the Cloudflare Access account to create the app in.".into(),
                        ))
                    }
                };
                let policy =
                    access_policy_answer(answers).map_err(ReachabilityError::Validation)?;
                let install = self
                    .deps
                    .records
                    .instance_id()
                    .await
                    .map_err(IngressError::from)?;
                Ok(AccessRun {
                    provider_id,
                    existing: None,
                    name: access_api::app_name(address, &install),
                    policy,
                })
            }
        }
    }

    /// The teams and users a signed-in apply was answered with, each one
    /// checked to exist so a typo is refused rather than locking people out.
    async fn gate_allow(
        &self,
        answers: &std::collections::BTreeMap<String, Value>,
    ) -> Result<Option<GateAllowList>, ReachabilityError> {
        let Some(list) = gate_allow_answer(answers).map_err(ReachabilityError::Validation)? else {
            return Ok(None);
        };
        let db = self.deps.db.as_ref();
        if !list.teams.is_empty() {
            let found: HashSet<i32> = teams::Entity::find()
                .filter(teams::Column::Id.is_in(list.teams.clone()))
                .all(db)
                .await?
                .into_iter()
                .map(|t| t.id)
                .collect();
            if let Some(missing) = list.teams.iter().find(|id| !found.contains(id)) {
                return Err(ReachabilityError::Validation(format!(
                    "Team {missing} does not exist; pick the teams that may sign in again."
                )));
            }
        }
        if !list.users.is_empty() {
            let found: HashSet<i32> = users::Entity::find()
                .filter(users::Column::Id.is_in(list.users.clone()))
                .all(db)
                .await?
                .into_iter()
                .map(|u| u.id)
                .collect();
            if let Some(missing) = list.users.iter().find(|id| !found.contains(id)) {
                return Err(ReachabilityError::Validation(format!(
                    "User {missing} does not exist; pick the people who may sign in again."
                )));
            }
        }
        Ok(Some(list))
    }

    /// Who `host` is for now, as stored: public when it is not attached.
    async fn current_audience(&self, host: &str) -> Result<AddressAudience, ReachabilityError> {
        let db = self.deps.db.as_ref();
        let Some(row) = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .one(db)
            .await?
        else {
            return Ok(AddressAudience::default());
        };
        Ok(with_principals(db, &row, address_audience_of(&row)).await?)
    }

    /// The audience change a stored plan's option makes, for the step-up
    /// check (ADR 064 Security): the address, who it is for now, and who
    /// it is for after. `None` when the option changes no audience.
    pub async fn audience_change(
        &self,
        project_id: i32,
        environment_id: i32,
        plan_id: &str,
        option: PlanOptionKind,
        answers: &std::collections::BTreeMap<String, Value>,
    ) -> Result<Option<(String, AddressAudience, AddressAudience)>, ReachabilityError> {
        let answered_address = answers.get(FIELD_ADDRESS).and_then(Value::as_str);
        let Some(stored) = reachability_plans::Entity::find_by_id(plan_id.to_string())
            .filter(reachability_plans::Column::ProjectId.eq(project_id))
            .filter(reachability_plans::Column::EnvironmentId.eq(environment_id))
            .one(self.deps.db.as_ref())
            .await?
        else {
            return Ok(None);
        };
        let Ok(planned) = serde_json::from_value::<ReachabilityPlan>(stored.plan.clone()) else {
            return Ok(None);
        };
        let changes = planned
            .options
            .iter()
            .find(|o| o.kind == option)
            .is_some_and(|o| o.steps.iter().any(|s| s.kind == StepKind::SetAudience));
        let address = answered_address
            .map(|a| a.trim().trim_end_matches('.').to_ascii_lowercase())
            .filter(|a| !a.is_empty())
            .or(stored.address.clone());
        match (changes, address) {
            (true, Some(address)) => {
                let before = self.current_audience(&address).await?;
                let after = match Audience::parse(&stored.audience) {
                    // ADR 065 D9: which app decides is known once the run
                    // has it; the gate changing is what needs the step-up.
                    Audience::SignedIn if planned.gate == Some(GateKind::CloudflareAccess) => {
                        AddressAudience::signed_in(GateKind::CloudflareAccess, None)
                    }
                    // ADR 065 D7: who may sign in is part of who it is for.
                    Audience::SignedIn => AddressAudience::signed_in(
                        GateKind::Temps,
                        gate_allow_answer(answers).map_err(ReachabilityError::Validation)?,
                    ),
                    // ADR 065 D6: who it admits is part of who it is for.
                    Audience::TailnetUsers => AddressAudience {
                        audience: Audience::TailnetUsers,
                        principals: planned.principals.clone(),
                        ..AddressAudience::default()
                    },
                    audience => AddressAudience {
                        audience,
                        ..AddressAudience::default()
                    },
                };
                Ok(Some((address, before, after)))
            }
            _ => Ok(None),
        }
    }

    /// A provider name nothing uses yet, so the run can find its own again.
    async fn unused_provider_name(&self, zone: &str) -> Result<String, ReachabilityError> {
        let taken: HashSet<String> = self
            .deps
            .dns_providers
            .list()
            .await
            .map_err(IngressError::from)?
            .into_iter()
            .map(|p| p.name.to_ascii_lowercase())
            .collect();
        let base = format!("Cloudflare {zone}");
        Ok(std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base} {n}")))
            .find(|name| !taken.contains(&name.to_ascii_lowercase()))
            .unwrap_or(base))
    }

    /// A name for a pasted Tailscale OAuth client no connector row has.
    async fn unused_credential_name(&self) -> Result<String, ReachabilityError> {
        let taken: HashSet<String> = ingress_connectors::Entity::find()
            .all(self.deps.db.as_ref())
            .await?
            .into_iter()
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        let base = "Tailscale".to_string();
        Ok(std::iter::once(base.clone())
            .chain((2..).map(|n| format!("{base} {n}")))
            .find(|name| !taken.contains(&name.to_ascii_lowercase()))
            .unwrap_or(base))
    }

    /// One run at a time per environment, and none while one is unfinished.
    async fn claim(
        &self,
        environment_id: i32,
        name: &str,
    ) -> Result<EnvironmentClaim, ReachabilityError> {
        EnvironmentClaim::for_run(
            self.deps.db.as_ref(),
            &self.active,
            &self.probes,
            environment_id,
            &format!("{name} is already being set up. Wait for that run to finish."),
        )
        .await
    }

    /// Carry out `input` in the background, holding `claim` until it is
    /// over: from the start, or on from `record`.
    fn spawn(&self, claim: EnvironmentClaim, input: RunInput, record: Option<RunRecord>) {
        let ops = self.ops(Some(input.project_id), Some(input.environment_id));
        let sink = DbSink {
            db: self.deps.db.clone(),
            run_id: input.run_id,
        };
        let timing = self.timing;
        tokio::spawn(async move {
            let record = match record {
                None => execute(&input, &ops, &sink, timing).await,
                Some(record) => resume(&input, record, &ops, &sink, timing).await,
            };
            info!(
                run_id = sink.run_id,
                state = record.state.as_str(),
                "reachability run finished"
            );
            drop(claim);
        });
    }

    /// Carry on a run that is waiting or was interrupted, from its first
    /// step not done.
    pub async fn resume(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
        request: ResumeRequest,
    ) -> Result<RunView, ReachabilityError> {
        let scope = self.scope(project_id, environment_id).await?;
        let row = self.find_run(project_id, environment_id, run_id).await?;
        self.resume_from(&scope, row, request).await
    }

    /// Resume the run as `row` read it. It is reopened only while it is
    /// still that version: an undo or decision that finished between this
    /// read and the claim is never undone by starting the run again.
    pub(super) async fn resume_from(
        &self,
        scope: &Scope,
        row: reachability_runs::Model,
        request: ResumeRequest,
    ) -> Result<RunView, ReachabilityError> {
        let (run_id, project_id, environment_id) = (row.id, scope.project.id, scope.environment.id);
        let state = RunState::parse(&row.state);
        // ADR 065 D4: a Serve slot held by something else, or Funnel on the
        // name, stops the run in conflict with nothing for Temps to
        // decide: the worker's owner fixes it, then resumes.
        let worker_conflict = state == RunState::Conflict && record_of(&row).conflicts().is_empty();
        match state {
            RunState::Waiting | RunState::Interrupted => {}
            RunState::Conflict if worker_conflict => {}
            RunState::Recovering => return Err(ReachabilityError::Conflict(RECOVERING.into())),
            RunState::Conflict | RunState::UndoPaused => {
                return Err(ReachabilityError::Conflict(
                    "Someone else changed a record this run works on. Decide whether to keep \
                     their value or let Temps set it first."
                        .into(),
                ))
            }
            other if other.is_active() => {
                return Err(ReachabilityError::Conflict(
                    "The run is still going.".into(),
                ))
            }
            _ => {
                return Err(ReachabilityError::Conflict(
                    "Only a waiting or interrupted run can be resumed. Plan again to start a \
                     new one."
                        .into(),
                ))
            }
        }
        let record = record_to_change(&row)?;
        if record.has_pending() {
            return Err(ReachabilityError::Conflict(RECOVERING.into()));
        }
        if record.journal.iter().any(|e| e.deleting) {
            return Err(ReachabilityError::Conflict(
                "Undo has started removing this run's tunnel, and a tunnel being removed is \
                 never reused. Undo the run again to finish, then make it reachable again."
                    .into(),
            ));
        }
        let mut input: RunInput = serde_json::from_value(row.context.clone()).map_err(|_| {
            ReachabilityError::Validation(
                "This run cannot be resumed: it was started before resuming existed. Undo it, \
                 then make it reachable again."
                    .into(),
            )
        })?;
        input.run_id = row.id;
        let token_still_needed = record.steps.iter().any(|s| {
            s.kind == StepKind::SaveDnsProvider
                && !matches!(s.status, RunStepStatus::Done | RunStepStatus::Skipped)
        });
        if token_still_needed {
            let token = request
                .answers
                .get(FIELD_TOKEN)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .ok_or_else(|| {
                    ReachabilityError::Validation(
                        "Paste the Cloudflare API token again: Temps never stores it until the \
                         run saves it."
                            .into(),
                    )
                })?
                .to_string();
            if let Some(zone) = input.new_tunnel.as_ref().map(|t| t.zone.clone()) {
                if let Some(refusal) = check_token(&self.http, &token, Some(&zone)).await.refusal()
                {
                    return Err(ReachabilityError::Validation(refusal));
                }
            }
            input.token = Some(token);
        }
        // ADR 065 D2: a pasted OAuth client is never stored until the run
        // saves it, so a resume before that needs it again.
        let credential_still_needed = record.steps.iter().any(|s| {
            s.kind == StepKind::SaveTailscaleCredential
                && !matches!(s.status, RunStepStatus::Done | RunStepStatus::Skipped)
        });
        if credential_still_needed {
            let answer = |key: &str| {
                request
                    .answers
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_string)
            };
            let credential = self.tailnet.pasted_credential(answer, true).await?;
            input.tailscale_credential = Some(credential);
        }
        let claim = self.claim(environment_id, &scope.environment.name).await?;
        let (read_state, read_at) = (row.state.clone(), row.updated_at);
        let mut active: reachability_runs::ActiveModel = row.into();
        active.state = Set(RunState::Running.as_str().to_string());
        active.error = Set(None);
        active.updated_at = Set(Utc::now());
        active.finished_at = Set(None);
        // Written under the claim, only over the version read above.
        let row = save_if_unchanged(self.deps.db.as_ref(), run_id, &read_state, read_at, active)
            .await
            .map_err(|error| match error {
                ReachabilityError::Conflict(_) => ReachabilityError::Conflict(format!(
                    "Run {run_id} changed after this resume read it (an undo or a decision \
                     finished first), so it was not started again. Reload the run to see where \
                     it stands."
                )),
                other => other,
            })?;
        info!(
            run_id,
            project_id, environment_id, "resuming a reachability run"
        );
        let view = run_view(&row);
        self.spawn(claim, input, Some(record));
        Ok(view)
    }

    async fn find_run(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
    ) -> Result<reachability_runs::Model, ReachabilityError> {
        reachability_runs::Entity::find_by_id(run_id)
            .filter(reachability_runs::Column::ProjectId.eq(project_id))
            .filter(reachability_runs::Column::EnvironmentId.eq(environment_id))
            .one(self.deps.db.as_ref())
            .await?
            .ok_or_else(|| ReachabilityError::NotFound(format!("Run {run_id} not found")))
    }

    pub async fn run(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
    ) -> Result<RunView, ReachabilityError> {
        Ok(run_view(
            &self.find_run(project_id, environment_id, run_id).await?,
        ))
    }

    /// The newest runs of an environment.
    pub async fn runs(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<Vec<RunView>, ReachabilityError> {
        self.scope(project_id, environment_id).await?;
        let rows = reachability_runs::Entity::find()
            .filter(reachability_runs::Column::ProjectId.eq(project_id))
            .filter(reachability_runs::Column::EnvironmentId.eq(environment_id))
            .order_by_desc(reachability_runs::Column::CreatedAt)
            .all(self.deps.db.as_ref())
            .await?;
        Ok(rows.iter().take(20).map(run_view).collect())
    }

    /// What undo of `run_id` would still remove: what its journal says it
    /// created and was not removed yet.
    pub async fn undo_pending(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
    ) -> Result<Vec<RunResource>, ReachabilityError> {
        let row = self.find_run(project_id, environment_id, run_id).await?;
        Ok(record_of(&row).created())
    }

    /// Remove exactly what the run created, newest first. A hostname choice
    /// it changed is put back as it was.
    pub async fn undo(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
    ) -> Result<UndoAttempt, ReachabilityError> {
        let row = self.find_run(project_id, environment_id, run_id).await?;
        self.undo_from(environment_id, row).await
    }

    /// Undo the run as `row` read it. What it saves is written only over
    /// that version, or what this undo wrote since: a decision recorded
    /// meanwhile is never overwritten, and this undo is refused instead.
    pub(crate) async fn undo_from(
        &self,
        environment_id: i32,
        row: reachability_runs::Model,
    ) -> Result<UndoAttempt, ReachabilityError> {
        let state = RunState::parse(&row.state);
        let record = record_to_change(&row)?;
        if state == RunState::Recovering || record.has_pending() {
            return Err(ReachabilityError::Conflict(RECOVERING.into()));
        }
        if state.is_active() {
            return Err(ReachabilityError::Conflict(
                "The run is still going. Wait for it to finish, then undo it.".into(),
            ));
        }
        if record.created().is_empty() && record.conflicts().is_empty() {
            return Err(ReachabilityError::Conflict(
                "Nothing is left to undo: everything this run created is already gone.".into(),
            ));
        }
        // Held until the undo's last write is saved: done, failed, or
        // cancelled with its request after removing some of what the run
        // created. The reconciler leaves a claimed environment alone.
        let claim = EnvironmentClaim::for_run(
            self.deps.db.as_ref(),
            &self.active,
            &self.probes,
            environment_id,
            "Another run on this environment is going. Wait for it to finish.",
        )
        .await?;
        // Read again under the claim: a resume or decision may have ended
        // between the read this undo planned from and the claim. Nothing is
        // removed unless the run is still exactly that version.
        let current = reachability_runs::Entity::find_by_id(row.id)
            .one(self.deps.db.as_ref())
            .await?
            .ok_or_else(|| ReachabilityError::NotFound(format!("Run {} not found", row.id)))?;
        if current.state != row.state || current.updated_at != row.updated_at {
            return Err(ReachabilityError::Conflict(format!(
                "Run {} changed after this undo read it (it is {} now): nothing was removed. \
                 Reload the run to see where it stands, then undo again if it still applies.",
                row.id, current.state
            )));
        }
        let ops = self.ops(row.project_id, row.environment_id);
        let mut journal = record.journal.clone();
        let sink = UndoSink {
            db: self.deps.db.clone(),
            run_id: row.id,
            seen: Mutex::new((row.state.clone(), row.updated_at)),
        };
        let outcome = undo(&mut journal, &ops, row.id, &sink).await;
        let settled = settle_undo(state, &outcome);
        let mut all = record.undo.clone();
        merge_undo_results(&mut all, outcome.results.iter().cloned());
        forget_settled_failures(&mut all, &journal, settled.undone);
        let mut active: reachability_runs::ActiveModel = row.into();
        active.journal = Set(serde_json::to_value(&journal).unwrap_or(Value::Array(vec![])));
        active.undo = Set(Some(serde_json::to_value(&all).unwrap_or(Value::Null)));
        active.state = Set(settled.state.as_str().to_string());
        active.error = Set(settled.error);
        if settled.undone {
            active.live_url = Set(None);
        }
        let now = Utc::now();
        active.updated_at = Set(now);
        active.finished_at = Set((!settled.state.is_active()).then_some(now));
        #[cfg(test)]
        if let Some(pause) = &self.before_undo_save {
            pause.0.notify_one();
            pause.1.notified().await;
        }
        // Written only over what this undo read and wrote itself: a
        // decision made meanwhile is never overwritten.
        let saved = sink.write(active).await;
        drop(claim);
        let saved = saved?;
        Ok(UndoAttempt {
            run: run_view(&saved),
            results: outcome.results,
        })
    }

    /// Answer a run's conflict (ADR 064 D4), journaled with its entry.
    /// Going forward the run becomes `interrupted`, to resume; while
    /// undoing, undo carries on at once.
    /// When `request` confirms deleting a Tailscale Service while undoing
    /// (ADR 065 D4): its tailnet, name and the definition the user was
    /// shown, for the step-up and the audit record.
    pub async fn service_to_delete(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
        request: &DecideRequest,
    ) -> Result<Option<(String, String, ServiceDefinition)>, ReachabilityError> {
        if request.decision != Decision::Overwrite {
            return Ok(None);
        }
        let row = self.find_run(project_id, environment_id, run_id).await?;
        if RunState::parse(&row.state) != RunState::UndoPaused {
            return Ok(None);
        }
        let record = record_of(&row);
        Ok(record
            .journal
            .iter()
            .find(|e| e.key == request.key)
            .and_then(|e| match (&e.intent, &e.shown_service) {
                (Intent::TailscaleService { tailnet, name, .. }, Some(shown)) => {
                    Some((tailnet.clone(), name.clone(), shown.clone()))
                }
                _ => None,
            }))
    }

    pub async fn decide(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
        request: DecideRequest,
    ) -> Result<Decided, ReachabilityError> {
        let row = self.find_run(project_id, environment_id, run_id).await?;
        self.decide_from(project_id, environment_id, row, request)
            .await
    }

    /// Answer a conflict on `row` as it was read. The answer is written only
    /// while the run is still in the state and version it was read in, so of
    /// two answers to the same conflict only the first counts; the other is
    /// refused and changes nothing. While a run or undo on the environment is
    /// going, it is refused too.
    pub(crate) async fn decide_from(
        &self,
        project_id: i32,
        environment_id: i32,
        row: reachability_runs::Model,
        request: DecideRequest,
    ) -> Result<Decided, ReachabilityError> {
        let run_id = row.id;
        let state = RunState::parse(&row.state);
        let undoing = match state {
            RunState::Conflict => false,
            RunState::UndoPaused => true,
            _ => {
                return Err(ReachabilityError::Conflict(
                    "This run is not waiting for a decision.".into(),
                ))
            }
        };
        // Held until the answer is saved: an undo that is already removing
        // what the run made finishes and saves first, and one that starts
        // later reads this answer. Without it an answer could be saved over
        // a run whose address is being removed, for a resume to carry on.
        let claim = EnvironmentClaim::take(&self.active, &self.probes, environment_id)?
            .ok_or_else(|| {
                ReachabilityError::Conflict(
                    "Another run or undo on this environment is going, and this answer was not \
                     saved. Wait for it to finish, then reload the run and answer again if it \
                     still asks."
                        .into(),
                )
            })?;
        let mut record = record_to_change(&row)?;
        let ops = self.ops(Some(project_id), Some(environment_id));
        decide(
            &mut record.journal,
            &request.key,
            request.decision,
            undoing,
            &ops.providers(),
        )
        .map_err(ReachabilityError::Validation)?;
        let kept = kept_by_decision(&record.journal, &request.key, request.decision, undoing);
        let left = record.conflicts().len();
        // The decision settled the last of it: nothing is left for undo to
        // carry on with, so the run is undone here.
        let settled = undoing && left == 0 && record.created().is_empty() && !record.has_pending();
        let now = Utc::now();
        let (read_state, read_at) = (row.state.clone(), row.updated_at);
        let mut active: reachability_runs::ActiveModel = row.into();
        active.journal = Set(serde_json::to_value(&record.journal).unwrap_or(Value::Array(vec![])));
        if kept.is_some() || settled {
            let mut all = record.undo.clone();
            merge_undo_results(&mut all, kept.iter().cloned());
            forget_settled_failures(&mut all, &record.journal, settled);
            active.undo = Set(Some(serde_json::to_value(&all).unwrap_or(Value::Null)));
        }
        active.updated_at = Set(now);
        if settled {
            active.state = Set(RunState::Undone.as_str().to_string());
            active.error = Set(None);
            active.live_url = Set(None);
            active.finished_at = Set(Some(now));
        } else if left == 0 {
            active.state = Set(if undoing {
                RunState::Failed.as_str().to_string()
            } else {
                RunState::Interrupted.as_str().to_string()
            });
            active.error = Set(Some(if undoing {
                "Decided; undo carries on.".to_string()
            } else {
                "Decided. Resume the run to carry on, or undo it.".to_string()
            }));
        }
        let saved =
            save_if_unchanged(self.deps.db.as_ref(), run_id, &read_state, read_at, active).await?;
        // Undo, carried on below, takes it for itself.
        drop(claim);
        info!(run_id, key = %request.key, decision = ?request.decision, "reachability conflict decided");
        let kept: Vec<UndoResult> = kept.into_iter().collect();
        if settled {
            info!(
                run_id,
                "reachability run undone: the decision settled the last of it"
            );
            return Ok(Decided {
                run: run_view(&saved),
                undo: Some(kept),
            });
        }
        if undoing && left == 0 {
            let attempt = self.undo(project_id, environment_id, run_id).await?;
            return Ok(Decided {
                run: attempt.run,
                undo: Some(kept.into_iter().chain(attempt.results).collect()),
            });
        }
        Ok(Decided {
            run: run_view(&saved),
            undo: None,
        })
    }

    /// What undo would remove once `request` is decided: what the run still
    /// has to undo, plus what the decision turns back into something to
    /// undo (a restore). What a decision may set in motion is authorized
    /// before it is made.
    pub async fn undo_pending_after(
        &self,
        project_id: i32,
        environment_id: i32,
        run_id: i32,
        request: &DecideRequest,
    ) -> Result<Vec<RunResource>, ReachabilityError> {
        let row = self.find_run(project_id, environment_id, run_id).await?;
        let mut record = record_to_change(&row)?;
        if RunState::parse(&row.state) != RunState::UndoPaused {
            return Ok(record.created());
        }
        let ops = self.ops(Some(project_id), Some(environment_id));
        decide(
            &mut record.journal,
            &request.key,
            request.decision,
            true,
            &ops.providers(),
        )
        .map_err(ReachabilityError::Validation)?;
        Ok(record.created())
    }

    // ----- D8 ----------------------------------------------------------

    pub async fn token_check(&self, request: TokenCheckRequest) -> TokenCheckResult {
        let zone = request.zone.as_deref().filter(|z| !z.trim().is_empty());
        match (zone, request.hostname.as_deref()) {
            (None, Some(hostname)) => {
                check_token_matching(
                    &self.http,
                    request.token.expose(),
                    Some(hostname),
                    ZoneMatch::Containing,
                )
                .await
            }
            _ => check_token(&self.http, request.token.expose(), zone).await,
        }
    }

    /// Whether a direct ingress answers on port 80, so HTTP-01 can work.
    pub async fn http01_available(&self) -> Result<bool, ReachabilityError> {
        let settings = self.settings().await?;
        Ok(self
            .directs(&settings)
            .await
            .iter()
            .any(|d| d.takes_port_80 && !d.ips.is_empty()))
    }
}

/// The run's journal exactly as stored, or why this Temps cannot read all
/// of it: an entry a newer Temps wrote (an edge rule, say, after rolling
/// back) fails the whole list.
fn stored_journal(journal: &Value) -> Result<Vec<JournalEntry>, String> {
    serde_json::from_value(journal.clone()).map_err(|e| e.to_string())
}

/// The run's progress, for a change that writes it back. A journal or step
/// list this Temps cannot read in full is refused, never replaced by an
/// empty one: that would lose what undo needs to remove what the run made.
fn record_to_change(row: &reachability_runs::Model) -> Result<RunRecord, ReachabilityError> {
    let unreadable = |what: &str, error: String| {
        ReachabilityError::Conflict(format!(
            "This run's {what} was written by a newer version of Temps, and this one cannot \
             read all of it ({error}). Nothing was changed: upgrade Temps again to resume, \
             undo or decide on this run."
        ))
    };
    let journal = stored_journal(&row.journal).map_err(|e| unreadable("journal", e))?;
    let steps = serde_json::from_value::<Vec<RunStep>>(row.steps.clone())
        .map_err(|e| unreadable("step list", e.to_string()))?;
    Ok(RunRecord {
        journal,
        steps,
        ..record_of(row)
    })
}

/// The journal recovery reconciles, or why it must leave the run alone:
/// it reads the whole record first, as every change does, so a journal or
/// step list this Temps cannot read in full is neither marked recovering
/// nor written back.
fn journal_to_recover(
    row: &reachability_runs::Model,
) -> Result<Vec<JournalEntry>, ReachabilityError> {
    record_to_change(row).map(|record| record.journal)
}

/// The run's progress as stored, for showing it: what does not decode
/// reads as empty. Use [`record_to_change`] before writing any of it back.
pub(crate) fn record_of(row: &reachability_runs::Model) -> RunRecord {
    RunRecord {
        state: RunState::parse(&row.state),
        steps: serde_json::from_value::<Vec<RunStep>>(row.steps.clone()).unwrap_or_default(),
        journal: serde_json::from_value(row.journal.clone()).unwrap_or_default(),
        undo: row
            .undo
            .clone()
            .and_then(|v| serde_json::from_value::<Vec<UndoResult>>(v).ok())
            .map(|stored| {
                let mut latest = Vec::new();
                merge_undo_results(&mut latest, stored);
                latest
            })
            .unwrap_or_default(),
        error: row.error.clone(),
        live_url: row.live_url.clone(),
    }
}

pub fn run_view(row: &reachability_runs::Model) -> RunView {
    let record = record_of(row);
    RunView {
        id: row.id,
        project_id: row.project_id,
        environment_id: row.environment_id,
        audience: Audience::parse(&row.audience),
        address: row.address.clone(),
        option: row.option.clone(),
        plan_id: row.plan_id.clone(),
        state: record.state,
        created: created(&record.journal),
        steps: record.steps,
        journal: record.journal,
        undo: record.undo,
        error: record.error,
        live_url: record.live_url,
        created_at: row.created_at,
        updated_at: row.updated_at,
        finished_at: row.finished_at,
    }
}

/// The IP allow list governing an environment when it lets in only private
/// ranges (ADR 064 D9): the environment's own policy, else the project's.
/// Whether password protection is on for the environment or its project.
fn password_protected(project: &projects::Model, environment: &environments::Model) -> bool {
    [
        project.deployment_config.as_ref(),
        environment.deployment_config.as_ref(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|config| config.security.as_ref())
    .filter_map(|security| security.password_protection.as_ref())
    .any(|password| password.enabled)
}

pub async fn private_rule(
    db: &sea_orm::DatabaseConnection,
    project_id: i32,
    environment_id: i32,
) -> Result<Option<PrivateAllowList>, sea_orm::DbErr> {
    let rows = project_ip_access_rules::Entity::find()
        .filter(project_ip_access_rules::Column::ProjectId.eq(project_id))
        .all(db)
        .await?;
    let own = rows
        .iter()
        .find(|r| r.environment_id == Some(environment_id));
    let (row, whose) = match own {
        Some(row) => (Some(row), "this environment's"),
        None => (
            rows.iter().find(|r| r.environment_id.is_none()),
            "the project's",
        ),
    };
    let Some(row) = row else {
        return Ok(None);
    };
    let cidrs: Vec<String> = row.cidrs.0.iter().map(|e| e.cidr.clone()).collect();
    if row.mode != "allow" || !only_private(&cidrs) {
        return Ok(None);
    }
    Ok(Some(PrivateAllowList {
        rule: format!("{whose} IP access allow list ({})", cidrs.join(", ")),
        cidr: cidrs.first().cloned().unwrap_or_default(),
    }))
}

/// The hosts the control plane is reached at, each with what it resolves
/// to: what generated records point at (the edge target), else the
/// console's own host when the console is not reached through Temps Cloud.
async fn control_plane_hosts(settings: &temps_config::AppSettings) -> Vec<ControlPlaneHost> {
    let mut hosts = Vec::new();
    if let Some(edge) = settings.edge_target.as_deref().map(str::trim) {
        if !edge.is_empty() {
            hosts.push(edge.to_string());
        }
    }
    if !settings.cloud.console_access_enabled {
        if let Some(host) = settings
            .external_url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_string))
        {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    let mut resolved = Vec::with_capacity(hosts.len());
    for host in hosts {
        let ips = resolve(&host).await.unwrap_or_default();
        resolved.push(ControlPlaneHost { host, ips });
    }
    resolved
}

/// Look up `host`. `Ok(empty)` when it has no address record.
pub(super) async fn resolve(host: &str) -> Result<Vec<IpAddr>, String> {
    if let Some(ip) = parse_reported_ip(host) {
        return Ok(vec![ip]);
    }
    match tokio::time::timeout(LOOKUP_TIMEOUT, tokio::net::lookup_host((host, 443))).await {
        Err(_) => Err("the lookup timed out".to_string()),
        // The resolver reports "no such name" and "no address" as errors.
        Ok(Err(_)) => Ok(Vec::new()),
        Ok(Ok(addresses)) => {
            let mut ips: Vec<IpAddr> = addresses.map(|a| a.ip()).collect();
            ips.dedup();
            Ok(ips)
        }
    }
}

/// Where an undo saves the run: every write only over the version this
/// undo read or last wrote, so an answer recorded meanwhile (a decision, or
/// another undo) is never overwritten, and the loser is refused.
struct UndoSink {
    db: Arc<DatabaseConnection>,
    run_id: i32,
    /// The state and `updated_at` the row had when this undo last read or
    /// wrote it.
    seen: Mutex<(String, temps_core::DBDateTime)>,
}

impl UndoSink {
    async fn write(
        &self,
        active: reachability_runs::ActiveModel,
    ) -> Result<reachability_runs::Model, ReachabilityError> {
        // A pair of plain values: one left by a panicking holder is still
        // whole.
        let (state, at) = self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let saved = save_if_unchanged(self.db.as_ref(), self.run_id, &state, at, active).await?;
        *self
            .seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            (saved.state.clone(), saved.updated_at);
        Ok(saved)
    }
}

#[async_trait]
impl super::run::JournalSink for UndoSink {
    /// A journal with an entry still pending (undo waits on an agent to take
    /// a Serve entry off, say) is saved with the run `recovering`, in the
    /// same write: if Temps stops before the undo ends, the reconciler picks
    /// it up.
    async fn save_journal(&self, journal: &[JournalEntry]) -> Result<(), String> {
        let now = Utc::now();
        let mut active = reachability_runs::ActiveModel {
            journal: Set(serde_json::to_value(journal).map_err(text)?),
            updated_at: Set(now),
            ..Default::default()
        };
        if journal.iter().any(|e| e.state == JournalState::Pending) {
            active.state = Set(RunState::Recovering.as_str().to_string());
            active.error = Set(Some(RECOVERING.to_string()));
            active.finished_at = Set(None);
        }
        self.write(active)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

/// Saves a run's progress on its row.
struct DbSink {
    db: Arc<DatabaseConnection>,
    run_id: i32,
}

#[async_trait]
impl RunSink for DbSink {
    async fn save(&self, record: &RunRecord) -> Result<(), String> {
        let now = Utc::now();
        let journal = serde_json::to_value(&record.journal).map_err(text)?;
        let row = reachability_runs::ActiveModel {
            id: Set(self.run_id),
            state: Set(record.state.as_str().to_string()),
            steps: Set(serde_json::to_value(&record.steps).unwrap_or(Value::Null)),
            journal: Set(journal),
            undo: Set(if record.undo.is_empty() {
                None
            } else {
                serde_json::to_value(&record.undo).ok()
            }),
            error: Set(record.error.clone()),
            live_url: Set(record.live_url.clone()),
            updated_at: Set(now),
            finished_at: Set((!record.state.is_active()).then_some(now)),
            ..Default::default()
        };
        row.update(self.db.as_ref()).await.map(|_| ()).map_err(text)
    }
}

/// The run's steps against the real services.
/// What a reachability run does for real. Providers' own effects are
/// implemented on it in their modules (ADR-117 D3).
pub struct LiveOps {
    pub(crate) deps: Arc<ReachabilityDeps>,
    pub(crate) http: reqwest::Client,
    /// The providers whose steps a run hands over.
    providers: ProviderRegistry,
    pub(crate) tailnet: Arc<Tailnet>,
    /// The ADR 031 ownership scope of the DNS records a run sets.
    project_id: Option<i32>,
    environment_id: Option<i32>,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl LiveOps {
    /// `host` as attached to the run's own environment. An address on any
    /// other environment, or a run without one, is never read or changed
    /// here: a run, or its undo, only ever acts on its own addresses.
    pub(crate) async fn own_address(
        &self,
        host: &str,
    ) -> Result<Option<project_custom_domains::Model>, String> {
        let Some(environment_id) = self.environment_id else {
            return Ok(None);
        };
        project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .filter(project_custom_domains::Column::EnvironmentId.eq(environment_id))
            .one(self.deps.db.as_ref())
            .await
            .map_err(text)
    }

    /// Of `ids` (address ids a run journaled, [`private_address_id`]), the
    /// ones still the run's: a custom domain still attached to the run's
    /// project and environment, or a domain of the run's environment.
    /// Reassigning a custom domain keeps its id, so an id the journal names
    /// may be another project's address now: it is dropped, and nothing
    /// that serves it is ever read for this run, or named to its readers.
    pub(crate) async fn still_own_address_ids(
        &self,
        ids: &[String],
    ) -> Result<Vec<String>, String> {
        use sea_orm::QuerySelect;
        let (Some(project_id), Some(environment_id)) = (self.project_id, self.environment_id)
        else {
            return Ok(Vec::new());
        };
        // The numeric ids of `ids` written as `private_address_id(custom, n)`.
        let numbered = |custom: bool| -> Vec<i32> {
            ids.iter()
                .filter_map(|id| {
                    let (_, n) = id.split_once(':')?;
                    let n: i32 = n.parse().ok()?;
                    (private_address_id(custom, n) == *id).then_some(n)
                })
                .collect()
        };
        let custom = numbered(true);
        let environment = numbered(false);
        let mut own = Vec::new();
        if !custom.is_empty() {
            let rows: Vec<i32> = project_custom_domains::Entity::find()
                .select_only()
                .column(project_custom_domains::Column::Id)
                .filter(project_custom_domains::Column::Id.is_in(custom))
                .filter(project_custom_domains::Column::ProjectId.eq(project_id))
                .filter(project_custom_domains::Column::EnvironmentId.eq(environment_id))
                .into_tuple()
                .all(self.deps.db.as_ref())
                .await
                .map_err(text)?;
            own.extend(rows.into_iter().map(|id| private_address_id(true, id)));
        }
        if !environment.is_empty() {
            let rows: Vec<i32> = environment_domains::Entity::find()
                .select_only()
                .column(environment_domains::Column::Id)
                .filter(environment_domains::Column::Id.is_in(environment))
                .filter(environment_domains::Column::EnvironmentId.eq(environment_id))
                .into_tuple()
                .all(self.deps.db.as_ref())
                .await
                .map_err(text)?;
            own.extend(rows.into_iter().map(|id| private_address_id(false, id)));
        }
        own.sort();
        own.dedup();
        Ok(own)
    }

    fn dns_scope(&self) -> OwnershipScope {
        OwnershipScope {
            project_id: self.project_id,
            environment_id: self.environment_id,
            controller: Some(DNS_CONTROLLER),
            run_id: None,
        }
    }

    /// The record label for `host` in its managed zone.
    async fn label_of(&self, host: &str) -> Result<String, String> {
        let (_, managed) = self
            .deps
            .dns_providers
            .find_provider_for_domain(host)
            .await
            .map_err(text)?
            .ok_or_else(|| format!("No DNS provider in Temps manages {host}."))?;
        let zone = managed.domain.trim_end_matches('.').to_ascii_lowercase();
        Ok(if host == zone {
            "@".to_string()
        } else {
            host.strip_suffix(&format!(".{zone}"))
                .unwrap_or(host)
                .to_string()
        })
    }
}

/// Add `new` results to `all`, each replacing what an earlier attempt said
/// about the same resource: the run shows where each resource stands now,
/// so a removal that failed and then succeeded shows as removed. Each
/// attempt's own results are audited as they were.
pub(crate) fn merge_undo_results(
    all: &mut Vec<UndoResult>,
    new: impl IntoIterator<Item = UndoResult>,
) {
    for result in new {
        all.retain(|earlier| earlier.resource != result.resource);
        all.push(result);
    }
}

/// Drop what earlier attempts reported as failed for a resource that is
/// settled now: its journal entry is gone (`absent`) or kept on purpose,
/// whether this attempt settled it with a result of its own or found it
/// already settled (a record a retry finds gone reports nothing). A run that
/// is undone has nothing left to retry, so no failure of it stands. What
/// each attempt reported is audited as it was; this is only where the run
/// stands now.
pub(crate) fn forget_settled_failures(
    all: &mut Vec<UndoResult>,
    journal: &[JournalEntry],
    undone: bool,
) {
    all.retain(|result| {
        result.ok
            || (!undone
                && !journal.iter().any(|entry| {
                    matches!(entry.state, JournalState::Absent | JournalState::Kept)
                        && entry.resource.as_ref() == Some(&result.resource)
                }))
    });
}

/// The result a `keep` decision while undoing settles: the resource is left
/// as it is, on purpose. `None` when nothing of the run's is left there, or
/// when undo itself still settles it (it reports that).
fn kept_by_decision(
    journal: &[JournalEntry],
    key: &str,
    decision: Decision,
    undoing: bool,
) -> Option<UndoResult> {
    if !undoing || decision != Decision::Keep {
        return None;
    }
    let entry = journal.iter().find(|e| e.key == key)?;
    if entry.state != JournalState::Absent {
        return None;
    }
    let resource = entry.resource.clone()?;
    Some(UndoResult::kept(
        resource.clone(),
        format!("Kept {}", resource.describe()),
        "you chose to keep it as it is",
    ))
}

/// Write a run's change only while it is still in the state and version it
/// was read in, in one conditional update; otherwise refuse it, changing
/// nothing.
async fn save_if_unchanged(
    db: &sea_orm::DatabaseConnection,
    run_id: i32,
    read_state: &str,
    read_at: temps_core::DBDateTime,
    active: reachability_runs::ActiveModel,
) -> Result<reachability_runs::Model, ReachabilityError> {
    let written = reachability_runs::Entity::update_many()
        .set(active)
        .filter(reachability_runs::Column::Id.eq(run_id))
        .filter(reachability_runs::Column::State.eq(read_state))
        .filter(reachability_runs::Column::UpdatedAt.eq(read_at))
        .exec(db)
        .await?;
    if written.rows_affected == 0 {
        return Err(ReachabilityError::Conflict(format!(
            "Run {run_id} changed while this request was working on it: another decision or \
             undo was recorded first, and this one was not saved over it. Reload the run to see \
             where it stands, then decide or undo again if it still asks."
        )));
    }
    reachability_runs::Entity::find_by_id(run_id)
        .one(db)
        .await?
        .ok_or_else(|| ReachabilityError::NotFound(format!("Run {run_id} not found")))
}

/// What one undo attempt did: the run as it is now, and what this attempt
/// did to each resource (the run's `undo` also holds earlier attempts').
#[derive(Debug, Clone)]
pub struct UndoAttempt {
    pub run: RunView,
    pub results: Vec<UndoResult>,
}

/// What answering a conflict did: the run as it is now and, when the
/// decision carried undo on, what that undo did to each resource (empty when
/// the decision settled the last of it).
#[derive(Debug, Clone)]
pub struct Decided {
    pub run: RunView,
    pub undo: Option<Vec<UndoResult>>,
}

/// Where a run stands after an undo attempt that started in `state`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UndoSettlement {
    pub state: RunState,
    pub error: Option<String>,
    /// Everything is settled: the run is undone and no longer live.
    pub undone: bool,
}

/// Settle a run after an undo attempt. A resource kept on purpose is
/// settled like one removed: it never keeps the run from being undone, nor
/// leaves undo to be retried; only a removal that failed does.
pub(crate) fn settle_undo(state: RunState, outcome: &UndoOutcome) -> UndoSettlement {
    let failed: Vec<String> = outcome
        .results
        .iter()
        .filter(|r| !r.ok)
        .map(|r| format!("{}: {}", r.label, r.error.clone().unwrap_or_default()))
        .collect();
    if let Some(stopped) = &outcome.stopped {
        let (state, why) = match stopped {
            Stop::Conflict(why) => (RunState::UndoPaused, why),
            Stop::Pending(why) => (RunState::Recovering, why),
            Stop::Failed(why) => (state, why),
        };
        // The resource undo stopped at is named in its results with the
        // same reason: said once.
        let failed: Vec<String> = failed
            .iter()
            .filter(|f| !f.ends_with(&format!(": {why}")))
            .cloned()
            .collect();
        let error = if failed.is_empty() {
            format!("Undo stopped: {why}")
        } else {
            format!(
                "Undo stopped: {why} Also not removed: {}.",
                failed.join("; ")
            )
        };
        return UndoSettlement {
            state,
            error: Some(error),
            undone: false,
        };
    }
    if failed.is_empty() {
        return UndoSettlement {
            state: RunState::Undone,
            error: None,
            undone: true,
        };
    }
    UndoSettlement {
        state,
        error: Some(format!(
            "Could not remove everything: {}. Undo again to retry those.",
            failed.join("; ")
        )),
        undone: false,
    }
}

/// Undo a run's certificate record: delete the `domains` row the run created,
/// by its id, and its certificates; never a row created later under any
/// spelling of the name, and never one whose certificate was replaced by an
/// import since. Those are kept, a settled outcome undo does not retry:
/// a journal written before the id was kept cannot say which row the run
/// made (a name proves nothing: the row may have been deleted and
/// re-created by someone else since), and a replaced row is no longer the
/// run's. The reason tells the user they can delete it from Domains.
pub(crate) async fn delete_run_certificate(
    domains: &DomainService,
    host: &str,
    domain_id: Option<i32>,
) -> Result<CertificateUndo, String> {
    let Some(domain_id) = domain_id else {
        return Ok(CertificateUndo::Kept(format!(
            "this setup was recorded before Temps kept the id of the record it creates, so it \
             cannot tell its own record for {host} from one created later under the same \
             name. Delete it from Domains if you no longer need it."
        )));
    };
    match domains
        .delete_created_domain(domain_id, host)
        .await
        .map_err(text)?
    {
        temps_domains::CreatedDomainRemoval::Deleted { .. }
        | temps_domains::CreatedDomainRemoval::AlreadyGone => Ok(CertificateUndo::Removed),
        temps_domains::CreatedDomainRemoval::Replaced { domain_id, reason } => {
            Ok(CertificateUndo::Kept(format!(
                "domain {domain_id} is no longer the record this setup created: {reason}. \
                 Delete it from Domains if you no longer need it."
            )))
        }
    }
}

#[async_trait]
impl RunOps for LiveOps {
    async fn find(&self, intent: &Intent) -> Result<Option<RunResource>, String> {
        let db = self.deps.db.as_ref();
        Ok(match intent {
            Intent::DnsProvider { name } => self
                .deps
                .dns_providers
                .list()
                .await
                .map_err(text)?
                .into_iter()
                .find(|p| p.name.eq_ignore_ascii_case(name))
                .map(|p| RunResource::DnsProvider {
                    id: p.id,
                    name: p.name,
                }),
            Intent::ManagedDomain {
                provider_id,
                domain,
            } => {
                self.managed_zone(*provider_id, domain)
                    .await?
                    .map(|_| RunResource::ManagedDomain {
                        provider_id: *provider_id,
                        domain: domain.clone(),
                    })
            }
            Intent::AutoManageEnabled {
                provider_id,
                domain,
            } => self
                .managed_zone(*provider_id, domain)
                .await?
                .filter(|z| z.auto_manage)
                .map(|_| RunResource::AutoManageEnabled {
                    provider_id: *provider_id,
                    domain: domain.clone(),
                }),
            Intent::Connector { name } => ingress_connectors::Entity::find()
                .filter(ingress_connectors::Column::Name.eq(name.clone()))
                .filter(ingress_connectors::Column::Status.ne(crate::service::STATUS_DELETING))
                .one(db)
                .await
                .map_err(text)?
                .map(|c| RunResource::Connector {
                    id: c.id,
                    name: c.name,
                }),
            // Never adopted by name (run.rs `look`): only the id its own
            // create returned is the run's.
            Intent::CustomDomain { .. } => {
                return Err("Custom domains are never adopted by name.".to_string())
            }
            Intent::HostnameChoice {
                hostname,
                connector_id,
                previous,
            } => (self.hostname_choice(hostname).await? == Some(Some(*connector_id))).then(|| {
                RunResource::HostnameChoice {
                    hostname: hostname.clone(),
                    connector_id: *connector_id,
                    previous: *previous,
                }
            }),
            // Records are looked up by `read_dns_record`, which says who
            // wrote them (run.rs `look`).
            Intent::DnsRecord { .. } | Intent::DnsChange { .. } => {
                return Err("DNS records are looked up at their provider.".to_string())
            }
            // Looked up by this run's reference to it (run.rs `look`).
            Intent::TailscaleServe { .. } => {
                return Err("Serve entries are looked up by the run's reference.".to_string())
            }
            Intent::AddressAudience {
                hostname, after, ..
            } => self
                .address_audience(hostname)
                .await?
                .filter(|current| current == after)
                .map(|_| RunResource::AddressAudience {
                    hostname: hostname.clone(),
                    before: match intent {
                        Intent::AddressAudience { before, .. } => before.clone(),
                        _ => AddressAudience::public(),
                    },
                    after: after.clone(),
                }),
            // Never looked up by name: only the id `start_certificate`
            // returns proves which row a run made (run.rs `look`).
            Intent::Certificate { .. } => {
                return Err("A certificate record is known only by the id its run kept.".to_string())
            }
            // Looked up in the provider's account (cloudflare/run.rs `look`).
            Intent::AccessApp { .. } => {
                return Err("Access apps are looked up by Cloudflare.".to_string())
            }
            // Looked up by Tailscale (tailscale/run.rs `look`).
            Intent::TailscaleCredential { .. } => {
                return Err("Tailscale OAuth clients are looked up by Tailscale.".to_string())
            }
            Intent::TailscaleService { .. } => {
                return Err("Tailscale Services are looked up by their marker.".to_string())
            }
            // Looked up by this run's reference (run.rs `look`).
            Intent::EdgeRule { .. } => {
                return Err("Cloudflare rules are looked up by their reference.".to_string())
            }
            // Looked up on the address's column (run.rs `look`).
            Intent::HttpPolicy { .. } => {
                return Err("A recorded choice is looked up on the address.".to_string())
            }
            Intent::EnvironmentHosts { connector_id, name } => self
                .environment_hosts(*connector_id)
                .await?
                .then(|| RunResource::EnvironmentHosts {
                    connector_id: *connector_id,
                    name: name.clone(),
                }),
        })
    }

    async fn save_dns_provider(&self, name: &str, _zone: &str, token: &str) -> Result<i32, String> {
        let credentials = ProviderCredentials::Cloudflare(CloudflareCredentials {
            api_token: token.to_string(),
            account_id: None,
        });
        self.deps
            .dns_providers
            .test_credentials(&DnsProviderType::Cloudflare, &credentials)
            .await
            .map_err(|e| format!("Cloudflare did not accept the token: {e}"))?;
        let provider = self
            .deps
            .dns_providers
            .create(CreateProviderRequest {
                name: name.to_string(),
                provider_type: DnsProviderType::Cloudflare,
                credentials,
                description: Some("Added by Make it reachable".to_string()),
                record_scope: Vec::new(),
            })
            .await
            .map_err(text)?;
        Ok(provider.id)
    }

    async fn delete_dns_provider(&self, id: i32) -> Result<(), String> {
        self.deps.dns_providers.delete(id).await.map_err(text)
    }

    async fn managed_zone(
        &self,
        provider_id: i32,
        zone: &str,
    ) -> Result<Option<ZoneState>, String> {
        Ok(self
            .deps
            .dns_providers
            .list_managed_domains(provider_id)
            .await
            .map_err(text)?
            .into_iter()
            .find(|z| z.domain.trim_end_matches('.').eq_ignore_ascii_case(zone))
            .map(|z| ZoneState {
                auto_manage: z.auto_manage,
                verified: z.verified,
            }))
    }

    async fn add_managed_zone(&self, provider_id: i32, zone: &str) -> Result<(), String> {
        self.deps
            .dns_providers
            .add_managed_domain(
                provider_id,
                AddManagedDomainRequest {
                    domain: zone.to_string(),
                    auto_manage: true,
                    proxied_by_default: false,
                    generated_hostname_mode: None,
                    sync_generated_records: false,
                },
            )
            .await
            .map(|_| ())
            .map_err(text)
    }

    async fn set_auto_manage(&self, provider_id: i32, zone: &str, on: bool) -> Result<(), String> {
        self.deps
            .dns_providers
            .update_managed_domain(
                provider_id,
                zone,
                UpdateManagedDomainRequest {
                    auto_manage: Some(on),
                    ..Default::default()
                },
            )
            .await
            .map(|_| ())
            .map_err(text)
    }

    async fn verify_zone(&self, provider_id: i32, zone: &str) -> Result<bool, String> {
        self.deps
            .dns_providers
            .verify_managed_domain(provider_id, zone)
            .await
            .map_err(text)
    }

    async fn remove_managed_zone(&self, provider_id: i32, zone: &str) -> Result<(), String> {
        self.deps
            .dns_providers
            .remove_managed_domain(provider_id, zone)
            .await
            .map_err(text)
    }

    async fn tunnel_status(&self, id: i32) -> Result<TunnelStatus, String> {
        let view = self.deps.connectors.get(id).await.map_err(text)?;
        Ok(TunnelStatus {
            status: view.status,
            last_error: view.last_error,
            replicas: view
                .nodes
                .into_iter()
                .map(|n| (n.node_id, n.state, n.ready_connections, n.last_error))
                .collect(),
        })
    }

    async fn mark_tunnel_deleting(&self, id: i32, name: &str) -> Result<Option<String>, String> {
        match self.deps.connectors.mark_deleting(id, name).await {
            Ok(tunnel_id) => Ok(tunnel_id),
            Err(IngressError::NotFound(_)) => Ok(None),
            Err(error) => Err(text(error)),
        }
    }

    async fn tunnel_hostnames(&self, id: i32) -> Result<Vec<String>, String> {
        self.deps
            .connectors
            .hostnames_served(id)
            .await
            .map(|hosts| hosts.into_iter().collect())
            .map_err(text)
    }

    async fn delete_tunnel(&self, id: i32, tunnel_id: Option<&str>) -> Result<(), String> {
        self.deps
            .connectors
            .finish_deletion(id, tunnel_id)
            .await
            .map_err(text)
    }

    async fn find_custom_domain(&self, host: &str) -> Result<Option<(i32, i32)>, String> {
        Ok(project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .one(self.deps.db.as_ref())
            .await
            .map_err(text)?
            .map(|d| (d.id, d.environment_id)))
    }

    async fn attach_domain(
        &self,
        project_id: i32,
        environment_id: i32,
        host: &str,
        initial: Option<&AddressAudience>,
    ) -> Result<i32, String> {
        let Some(initial) = initial else {
            return self
                .deps
                .custom_domains
                .create_custom_domain(
                    project_id,
                    environment_id,
                    host.to_string(),
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .map(|d| d.id)
                .map_err(text);
        };
        refuse_signed_in_wildcard(host, initial)?;
        // Tailnet principals live in their own table, keyed by the row's
        // id: a tailnet row is inserted with none, so it admits nobody
        // until setting the audience writes who it admits (ADR 065 D6).
        let restricted = initial.audience != Audience::Public;
        let initial = initial.clone();
        let id = self
            .deps
            .custom_domains
            .create_custom_domain_shaped(project_id, environment_id, host.to_string(), move |row| {
                set_address_audience_on(row, &AddressAudience::public(), &initial)
            })
            .await
            .map(|d| d.id)
            .map_err(text)?;
        if restricted {
            // ADR 068 D3, as when an audience is set: a restricted
            // environment loses its public tunnel host now.
            let connectors = self.deps.connectors.clone();
            tokio::spawn(async move { connectors.reconcile_all().await });
        }
        Ok(id)
    }

    async fn detach_domain(&self, id: i32, hostname: &str) -> Result<DomainDetach, String> {
        let (Some(project_id), Some(environment_id)) = (self.project_id, self.environment_id)
        else {
            return Err(format!(
                "Custom domain {id} cannot be checked against this run's project and \
                 environment: the run has none, so Temps did not remove it."
            ));
        };
        match self
            .deps
            .custom_domains
            .delete_owned_custom_domain(id, project_id, environment_id, hostname)
            .await
            .map_err(text)?
        {
            OwnedDomainDelete::Deleted => Ok(DomainDetach::Detached),
            OwnedDomainDelete::Gone => Ok(DomainDetach::Gone),
            OwnedDomainDelete::Moved { .. } => Ok(DomainDetach::Moved),
            OwnedDomainDelete::Renamed { .. } => Ok(DomainDetach::Renamed),
        }
    }

    async fn address_not_ours(
        &self,
        host: &str,
        attached: Option<i32>,
    ) -> Result<Option<String>, String> {
        let host = temps_domains::normalize_domain_name(host);
        let Some(row) = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .one(self.deps.db.as_ref())
            .await
            .map_err(text)?
        else {
            return Ok(None);
        };
        Ok(
            if Some(row.project_id) != self.project_id
                || Some(row.environment_id) != self.environment_id
            {
                Some(super::run::NEEDED_BY_MOVED_ADDRESS.to_string())
            } else if attached.is_some_and(|id| id != row.id) {
                Some(super::run::NEEDED_BY_REATTACHED_ADDRESS.to_string())
            } else {
                None
            },
        )
    }

    async fn hostname_choice(&self, host: &str) -> Result<Option<Option<i32>>, String> {
        self.deps
            .connectors
            .hostname_choice(host)
            .await
            .map_err(text)
    }

    async fn route_hostname(
        &self,
        host: &str,
        connector_id: i32,
        expected: Option<Option<i32>>,
    ) -> Result<(), String> {
        self.deps
            .connectors
            .choose_tunnel_if_unchanged(host, connector_id, expected)
            .await
            .map_err(text)
    }

    async fn restore_hostname_choice(
        &self,
        host: &str,
        previous: PreviousChoice,
    ) -> Result<(), String> {
        let request = match previous {
            PreviousChoice::Automatic => SetHostnameChoiceRequest {
                mode: HostnameMode::Automatic,
                connector_id: None,
            },
            PreviousChoice::Off => SetHostnameChoiceRequest {
                mode: HostnameMode::Off,
                connector_id: None,
            },
            PreviousChoice::Tunnel { connector_id } => SetHostnameChoiceRequest {
                mode: HostnameMode::Tunnel,
                connector_id: Some(connector_id),
            },
        };
        self.deps
            .connectors
            .set_hostname_choice(host, request)
            .await
            .map(|_| ())
            .map_err(text)
    }

    async fn hostname_state(&self, host: &str) -> Result<(String, String), String> {
        let view = self.deps.connectors.hostname(host).await.map_err(text)?;
        Ok((view.state, view.detail))
    }

    async fn read_dns_record(
        &self,
        host: &str,
        record_type: &str,
    ) -> Result<Option<DnsRecordState>, String> {
        let label = self.label_of(host).await?;
        let kind = dns_record_type(record_type);
        let snapshot = self
            .deps
            .records
            .read_record(host, &label, kind)
            .await
            .map_err(|e| format!("Could not read the {record_type} record for {host}: {e}"))?;
        Ok(snapshot.map(|s| DnsRecordState {
            provider_id: s.provider_id,
            label: label.clone(),
            record_id: s.record_id,
            record_type: s.record_type,
            content: s.content,
            modified_on: s.modified_on,
            managed: s.managed,
            run_id: s.run_id,
            proxied: Some(s.proxied),
            proxy_toggled_run_id: s.proxy_toggled_run_id,
        }))
    }

    async fn write_dns_record(
        &self,
        host: &str,
        record_type: &str,
        content: &str,
        run_id: Option<i32>,
        proxied: Option<bool>,
    ) -> Result<String, WriteError> {
        let label = self.label_of(host).await.map_err(WriteError::refused)?;
        let value = match record_type {
            "AAAA" => DnsRecordContent::AAAA {
                address: content.to_string(),
            },
            _ => DnsRecordContent::A {
                address: content.to_string(),
            },
        };
        self.deps
            .records
            .set_managed_record(
                host,
                DnsRecordRequest {
                    name: label.clone(),
                    content: value,
                    ttl: Some(300),
                    proxied: proxied.unwrap_or(false),
                },
                // `None` takes the zone's "proxied by default" (ADR 031).
                proxied,
                OwnershipScope {
                    run_id,
                    ..self.dns_scope()
                },
            )
            .await
            .map_err(|e| {
                // A refusal wrote nothing; a dropped call may have.
                let maybe_applied = matches!(
                    e,
                    temps_dns::DnsError::Request(_)
                        | temps_dns::DnsError::ConnectionFailed(_)
                        | temps_dns::DnsError::ApiError(_)
                        | temps_dns::DnsError::Database(_)
                );
                WriteError {
                    message: format!(
                        "Could not point {host} at {content}: {e}. If a record for it already \
                         exists and Temps does not manage it, remove that record first."
                    ),
                    maybe_applied,
                }
            })?;
        Ok(label)
    }

    async fn reclaim_dns_record(
        &self,
        host: &str,
        record_type: &str,
        run_id: i32,
    ) -> Result<(), String> {
        let label = self.label_of(host).await?;
        self.deps
            .records
            .reclaim_proxy_toggled_record(
                host,
                &label,
                dns_record_type(record_type),
                self.dns_scope(),
                run_id,
            )
            .await
            .map_err(text)
    }

    async fn remove_dns_record(
        &self,
        host: &str,
        label: &str,
        record_type: &str,
    ) -> Result<(), String> {
        self.deps
            .records
            .remove_managed_record(host, label, dns_record_type(record_type), self.dns_scope())
            .await
            .map_err(text)
    }

    /// Whether an active certificate `listener` can serve already covers
    /// `host`. The control plane's proxy goes by the row named `host`, the
    /// one-label wildcard covering it, or the wildcard named after it when
    /// that certificate lists `host` (Temps orders `*.example.com` with
    /// `example.com`, so the apex needs no order of its own). A worker is
    /// only ever sent the row named `host`, so only that one counts there.
    async fn certificate_state(
        &self,
        host: &str,
        listener: Listener,
    ) -> Result<CertificateState, String> {
        certificate_state_in(self.deps.db.as_ref(), host, listener, chrono::Utc::now()).await
    }

    async fn start_certificate(&self, host: &str, challenge: &str) -> Result<i32, String> {
        let host = temps_domains::normalize_domain_name(host);
        self.deps
            .domains
            .create_domain(&host, challenge)
            .await
            .map(|row| row.id)
            .map_err(text)
    }

    async fn finish_certificate(
        &self,
        host: &str,
        email: &str,
        challenge: &str,
    ) -> Result<(), String> {
        let host = temps_domains::normalize_domain_name(host);
        if challenge == "dns-01" {
            // The zone's DNS provider publishes the challenge record, public
            // resolvers are waited for, and the record is removed after.
            return self
                .deps
                .domains
                .issue_dns01_through_provider(&host, email, &self.deps.dns_providers)
                .await
                .map_err(|e| format!("Let's Encrypt could not issue {host} over DNS-01: {e}"));
        }
        self.deps
            .domains
            .issue_over_http01(&host, email)
            .await
            .map_err(|e| {
                format!(
                    "Let's Encrypt could not issue {host} over HTTP-01: {e}. Over HTTP-01 its \
                     DNS must point at this ingress with port 80 open to the internet."
                )
            })
    }

    async fn delete_certificate(
        &self,
        host: &str,
        domain_id: Option<i32>,
    ) -> Result<CertificateUndo, String> {
        delete_run_certificate(&self.deps.domains, host, domain_id).await
    }

    async fn resolve(&self, host: &str) -> Vec<IpAddr> {
        resolve(host).await.unwrap_or_default()
    }

    async fn reachability(&self, host: &str) -> AddressReachability {
        let service = ReachabilityService {
            deps: self.deps.clone(),
            http: self.http.clone(),
            tailnet: Arc::new(self.tailnet.uncached()),
            active: Arc::new(Mutex::new(HashSet::new())),
            timing: Timing::default(),
            providers: self.providers.clone(),
            probes: Arc::new(Probes::default()),
            #[cfg(test)]
            before_undo_save: None,
        };
        let directs = match service.settings().await {
            Ok(settings) => service.directs(&settings).await,
            Err(_) => Vec::new(),
        };
        let row = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .one(self.deps.db.as_ref())
            .await
            .ok()
            .flatten();
        let audience = row
            .as_ref()
            .map(|r| Audience::parse(&r.audience))
            .unwrap_or_default();
        let input = AddressInput {
            address: host.to_string(),
            audience,
            source: AddressSource::CustomDomain,
            custom_domain_id: row.as_ref().map(|r| r.id),
            private: row
                .as_ref()
                .filter(|_| audience.is_private())
                .map(|r| PrivateBinding {
                    address_id: private_address_id(true, r.id),
                    range: r.private_range.clone(),
                    node_id: r.private_node_id,
                    listener: r.private_listener.clone(),
                    via: r.private_via.clone(),
                    service: r.private_service.clone(),
                }),
        };
        service
            .judge(
                self.environment_id.unwrap_or_default(),
                &[input],
                &directs,
                true,
                "the environment",
                ProbeMode::Fresh,
            )
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| AddressReachability {
                address: host.to_string(),
                audience,
                source: AddressSource::CustomDomain,
                custom_domain_id: None,
                way_in: None,
                state: super::model::ReachState::Unknown,
                reason: "Not checked.".into(),
                action: None,
                network: None,
                nothing_set_up: false,
                private_dns: None,
                findings: Vec::new(),
            })
    }

    async fn address_audience(&self, host: &str) -> Result<Option<AddressAudience>, String> {
        let Some(row) = self.own_address(host).await? else {
            return Ok(None);
        };
        with_principals(self.deps.db.as_ref(), &row, address_audience_of(&row))
            .await
            .map(Some)
            .map_err(text)
    }

    async fn http_policy(&self, host: &str) -> Result<Option<Option<HttpPolicy>>, String> {
        Ok(self
            .own_address(host)
            .await?
            .map(|row| row.http_policy.as_deref().and_then(HttpPolicy::parse)))
    }

    async fn set_http_policy(&self, host: &str, policy: Option<HttpPolicy>) -> Result<(), String> {
        let row = self
            .own_address(host)
            .await?
            .ok_or_else(|| format!("{host} is not attached to this environment any more."))?;
        let mut active: project_custom_domains::ActiveModel = row.into();
        active.http_policy = Set(policy.map(|p| p.as_str().to_string()));
        active.update(self.deps.db.as_ref()).await.map_err(text)?;
        Ok(())
    }

    async fn set_address_audience(
        &self,
        host: &str,
        audience: &AddressAudience,
    ) -> Result<(), String> {
        let row = self
            .own_address(host)
            .await?
            .ok_or_else(|| format!("{host} is not attached to this environment any more."))?;
        refuse_signed_in_wildcard(&row.domain, audience)?;
        let current = address_audience_of(&row);
        use sea_orm::TransactionTrait;
        // ADR 065 D6: the audience and who it admits change together.
        let address_id = private_address_id(true, row.id);
        let txn = self.deps.db.begin().await.map_err(text)?;
        let mut active: project_custom_domains::ActiveModel = row.into();
        set_address_audience_on(&mut active, &current, audience);
        active.update(&txn).await.map_err(text)?;
        let list = if audience.audience == Audience::TailnetUsers {
            audience.principals.as_slice()
        } else {
            &[]
        };
        super::principals::replace(&txn, &address_id, list)
            .await
            .map_err(text)?;
        txn.commit().await.map_err(text)?;
        if audience.audience != Audience::Public {
            // ADR 068 D3: a restricted environment loses its public tunnel
            // host now, not at the next reconcile a minute later.
            let connectors = self.deps.connectors.clone();
            tokio::spawn(async move { connectors.reconcile_all().await });
        }
        Ok(())
    }

    async fn environment_hosts(&self, connector_id: i32) -> Result<bool, String> {
        Ok(ingress_connectors::Entity::find_by_id(connector_id)
            .one(self.deps.db.as_ref())
            .await
            .map_err(text)?
            .is_some_and(|c| c.environment_hosts))
    }

    async fn set_environment_hosts(&self, connector_id: i32, on: bool) -> Result<(), String> {
        let connector = ingress_connectors::Entity::find_by_id(connector_id)
            .one(self.deps.db.as_ref())
            .await
            .map_err(text)?;
        let Some(connector) = connector else {
            // Gone: its generated hosts went with it.
            return if on {
                Err(format!("Tunnel {connector_id} no longer exists."))
            } else {
                Ok(())
            };
        };
        super::environment_hosts::set_environment_hosts(self.deps.db.as_ref(), &connector, on)
            .await
            .map_err(text)?;
        // The reconciler generates and publishes (or withdraws) the hosts.
        let connectors = self.deps.connectors.clone();
        tokio::spawn(async move { connectors.reconcile_all().await });
        Ok(())
    }

    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    fn providers(&self) -> Vec<Box<dyn ProviderRun + '_>> {
        self.providers.runs(self)
    }
}

/// The gate a stored plan was made for (ADR 065 D7): the Temps sign-in
/// for plans stored before plans recorded one.
fn planned_gate(stored: &reachability_plans::Model) -> GateKind {
    stored
        .plan
        .get("gate")
        .cloned()
        .and_then(|gate| serde_json::from_value::<Option<GateKind>>(gate).ok())
        .flatten()
        .unwrap_or_default()
}

/// The label `host` is stored under when it sits directly under the preview
/// domain: environment domains and generated hostnames may be kept as the
/// bare label, which [`expand_environment_domain`] turns back into `host`.
fn preview_label(host: &str, preview_domain: &str) -> Option<String> {
    if preview_domain.trim().is_empty() {
        return None;
    }
    host.strip_suffix(&format!(".{}", preview_domain.trim_start_matches("*.")))
        .filter(|label| !label.is_empty() && !label.contains('.'))
        .map(str::to_string)
}

/// `hosts` and the label each is stored under, for looking up environment
/// domain rows in either form.
fn names_with_preview_labels(hosts: &[String], preview_domain: &str) -> Vec<String> {
    let mut names = hosts.to_vec();
    names.extend(
        hosts
            .iter()
            .filter_map(|host| preview_label(host, preview_domain)),
    );
    names
}

/// The address an environment domain row stands for, as `gather` builds it.
fn expand_environment_domain(domain: &str, preview_domain: &str) -> String {
    if domain.contains('.') {
        domain.trim_end_matches('.').to_ascii_lowercase()
    } else {
        PublicHostnameStrategy::Standard.environment_hostname(preview_domain, domain)
    }
}

fn dns_record_type(record_type: &str) -> DnsRecordType {
    match record_type {
        "AAAA" => DnsRecordType::AAAA,
        _ => DnsRecordType::A,
    }
}

/// Who a custom domain is for, as stored.
pub fn address_audience_of(row: &project_custom_domains::Model) -> AddressAudience {
    let audience = Audience::parse(&row.audience);
    let private = audience.is_private();
    let signed_in = audience == Audience::SignedIn;
    AddressAudience {
        audience,
        network_range: row.private_range.clone().filter(|_| private),
        private_node_id: row.private_node_id.filter(|_| private),
        private_listener: row.private_listener.clone().filter(|_| private),
        gate: signed_in.then(|| row.gate.as_deref().map(GateKind::parse).unwrap_or_default()),
        gate_allow: row
            .gate_allow
            .clone()
            .filter(|_| signed_in)
            .and_then(|value| serde_json::from_value::<GateAllowList>(value).ok())
            .map(GateAllowList::normalized)
            .filter(|list| !list.is_empty()),
        gate_access: match (
            signed_in,
            row.gate_access_provider_id,
            &row.gate_access_app_id,
            &row.gate_access_aud,
        ) {
            (true, Some(provider_id), Some(app_id), Some(aud)) => Some(AccessBinding {
                provider_id,
                app_id: app_id.clone(),
                aud: aud.clone(),
            }),
            _ => None,
        },
        // `listener` is phase 2's way in, which journals record as `None`.
        private_via: row
            .private_via
            .clone()
            .filter(|v| private && v != via::LISTENER),
        private_service: row.private_service.clone().filter(|_| private),
        principals: Vec::new(),
    }
}

/// ADR 065 D8: a signed-in address sends each visitor back to its own
/// callback, so it must be one hostname; `*.example.com` has none.
fn refuse_signed_in_wildcard(domain: &str, audience: &AddressAudience) -> Result<(), String> {
    if audience.audience == Audience::SignedIn && domain.starts_with("*.") {
        return Err(format!(
            "{domain} is a wildcard, which can't be signed-in: sign-in returns each \
             visitor to one hostname. Attach the hostnames you need and make those \
             signed-in instead."
        ));
    }
    Ok(())
}

/// `audience` with the list a `tailnet_users` row admits (ADR 065 D6).
async fn with_principals<C: sea_orm::ConnectionTrait>(
    db: &C,
    row: &project_custom_domains::Model,
    mut audience: AddressAudience,
) -> Result<AddressAudience, sea_orm::DbErr> {
    if audience.audience == Audience::TailnetUsers {
        audience.principals =
            super::principals::load(db, &private_address_id(true, row.id)).await?;
    }
    Ok(audience)
}

/// Write `audience` with what bounds it; a public one clears the private
/// and gate fields, so nothing stale routes it later. When who may open it
/// changes, every gate token issued before now stops working (ADR 065 D8).
fn set_address_audience_on(
    active: &mut project_custom_domains::ActiveModel,
    current: &AddressAudience,
    audience: &AddressAudience,
) {
    let private = audience.audience.is_private();
    active.audience = Set(audience.audience.as_str().to_string());
    active.private_range = Set(audience.network_range.clone().filter(|_| private));
    active.private_node_id = Set(audience.private_node_id.filter(|_| private));
    active.private_listener = Set(audience.private_listener.clone().filter(|_| private));
    let (_, gate, allow, ..) = audience.who();
    active.gate = Set(gate.map(|g| g.as_str().to_string()));
    active.gate_allow = Set(allow.and_then(|list| serde_json::to_value(list).ok()));
    // ADR 065 D9: only an Access address names an app.
    let access = audience
        .gate_access
        .clone()
        .filter(|_| gate == Some(GateKind::CloudflareAccess));
    active.gate_access_provider_id = Set(access.as_ref().map(|a| a.provider_id));
    active.gate_access_app_id = Set(access.as_ref().map(|a| a.app_id.clone()));
    active.gate_access_aud = Set(access.map(|a| a.aud));
    let gated = |a: &AddressAudience| a.audience == Audience::SignedIn;
    if (gated(current) || gated(audience)) && current.who() != audience.who() {
        active.gate_not_before = Set(Some(Utc::now()));
    }
    // ADR 065 D11: a private row always says how it is served.
    active.private_via = Set(private.then(|| {
        audience
            .private_via
            .clone()
            .unwrap_or_else(|| via::LISTENER.to_string())
    }));
    active.private_service = Set(audience.private_service.clone().filter(|_| private));
}

/// Row 0, when it answers the consent given at `consent_at`; `None` without
/// a consent, or when it was written for another one (an earlier consent
/// whose report is not yet deleted or replaced), as serving under it has
/// already stopped.
pub fn current_control_plane_report(
    row: node_public_ingress::Model,
    consent_at: Option<chrono::DateTime<Utc>>,
) -> Option<node_public_ingress::Model> {
    let consent_at = consent_at?;
    temps_core::private_ingress::report_answers_consent(row.listening.as_ref(), consent_at)
        .then_some(row)
}

/// A worker in private mode as its last report describes it.
/// How plans and statuses name the control plane serving a private address.
pub const CONTROL_PLANE_PRIVATE_NAME: &str = "this machine";

/// The CLI form of the control plane's consent (ADR-115 D2).
pub const CONTROL_PLANE_PRIVATE_COMMAND: &str =
    "bunx @temps-sdk/cli ingress private --listen <this machine's private address, or tailscale>";

/// Node 0 as a private worker (ADR-115 D6), from the consent and row 0.
/// `None` without consent. With consent and no row yet, or only a row that
/// answers another consent (a pass that read an earlier one may write after
/// the new one is given, and it describes that consent's listener, which may
/// be another address), the loop has not applied it, or none runs in this
/// process. The loop answers every new consent with a fresh report, so
/// waiting for one is short.
pub fn control_plane_private_fact(
    consent: Option<&temps_config::private_ingress::PrivateIngressConsent>,
    row: Option<&node_public_ingress::Model>,
) -> Option<PrivateWorkerFact> {
    let consent = consent?;
    let row = row.filter(|row| {
        temps_core::private_ingress::report_answers_consent(
            row.listening.as_ref(),
            consent.updated_at,
        )
    });
    let id = temps_core::CONTROL_PLANE_NODE_ID;
    Some(match row {
        Some(row) => private_worker_fact(id, CONTROL_PLANE_PRIVATE_NAME, row),
        None => PrivateWorkerFact {
            id,
            name: CONTROL_PLANE_PRIVATE_NAME.to_string(),
            listener: None,
            tailscale: false,
            admit: None,
            error: Some(
                "this machine has not reported applying the consent yet; it reports as soon as \
                 it serves it, before checking each address. If it stays like this, the proxy \
                 runs in another process (`temps serve --role console`), which cannot serve \
                 private addresses."
                    .to_string(),
            ),
        },
    })
}

pub fn private_worker_fact(
    id: i32,
    name: &str,
    row: &node_public_ingress::Model,
) -> PrivateWorkerFact {
    let listener = temps_routes::route_sync::private_listener_of(Some(row));
    let interfaces: Vec<ReportedInterface> = row
        .interfaces
        .clone()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();
    let error = row
        .listening
        .as_ref()
        .and_then(|l| l.get("error"))
        .and_then(Value::as_str)
        .filter(|e| !e.trim().is_empty())
        .map(str::to_string)
        .or_else(|| {
            listener.is_none().then(|| {
                "it reports no private listener; run `temps agent ingress status` on it."
                    .to_string()
            })
        });
    PrivateWorkerFact {
        id,
        name: name.to_string(),
        listener,
        tailscale: listener.is_some_and(|ip| {
            interfaces
                .iter()
                .any(|i| i.tailscale && parse_reported_ip(&i.address) == Some(ip))
        }),
        error,
        admit: temps_routes::route_sync::private_admit_of(Some(row)),
    }
}

/// What the control plane knows of `node_id` serving `binding` privately:
/// whether its private listener is on the recorded address, whether that
/// is its Tailscale address, and its last inside check of the address.
pub fn private_facts_of(
    binding: &PrivateBinding,
    node_id: i32,
    node: Option<&nodes::Model>,
    row: Option<&node_public_ingress::Model>,
    now: chrono::DateTime<Utc>,
) -> PrivateFacts {
    let control_plane = node_id == temps_core::CONTROL_PLANE_NODE_ID;
    let worker = if control_plane {
        CONTROL_PLANE_PRIVATE_NAME.to_string()
    } else {
        node.map(|n| n.name.clone())
            .unwrap_or_else(|| format!("node {node_id}"))
    };
    let recorded = binding
        .listener
        .as_deref()
        .and_then(|l| l.parse::<IpAddr>().ok());
    let listening_error = row
        .and_then(|r| r.listening.as_ref())
        .and_then(|l| l.get("error"))
        .and_then(Value::as_str)
        .filter(|e| !e.trim().is_empty())
        .map(str::to_string);
    let bound = match (node, row) {
        // ADR-115 D6: the control plane has no `nodes` row; its row 0 is
        // there only while the operator lets it serve private addresses.
        (_, None) if control_plane => Err(format!(
            "This machine does not serve private addresses under its current consent: it was \
             withdrawn, or this machine has not reported applying a new one yet. Serve them \
             again from this address's reachability plan in the console, or with \
             `{CONTROL_PLANE_PRIVATE_COMMAND}`."
        )),
        (None, _) if !control_plane => Err(format!("{worker} is no longer part of this cluster.")),
        (Some(n), _) if n.status != "active" => Err(format!(
            "{worker} is {}. Bring it back, or make the address reachable on another worker.",
            n.status
        )),
        (_, None) => Err(format!("{worker} has not reported its ingress yet.")),
        (_, Some(r)) if r.mode.as_deref() != Some("private") => Err(format!(
            "{worker} is not in private mode (it is `{}`). On it, as root, run              `{PRIVATE_COMMAND}`.",
            r.mode.as_deref().unwrap_or("off")
        )),
        _ if listening_error.is_some() => Err(listening_error.clone().unwrap_or_default()),
        (_, Some(r)) => match (temps_routes::route_sync::private_listener_of(Some(r)), recorded) {
            (Some(now_on), Some(recorded)) if now_on == recorded => Ok(()),
            (Some(now_on), Some(recorded)) => Err(format!(
                "its private listener is on {now_on} now, not {recorded}. Make the address                  reachable again to point it there."
            )),
            (None, _) => Err(format!("{worker}'s private listener is not running.")),
            (Some(_), None) => Err("the address records no listener.".to_string()),
        },
    };
    let tailscale = row
        .and_then(|r| r.interfaces.clone())
        .and_then(|v| serde_json::from_value::<Vec<ReportedInterface>>(v).ok())
        .unwrap_or_default()
        .iter()
        .any(|i| {
            i.tailscale && parse_reported_ip(&i.address).is_some_and(|ip| Some(ip) == recorded)
        });
    let inside = row
        .and_then(|r| r.private_checks.as_ref())
        .and_then(Value::as_array)
        .and_then(|checks| {
            checks.iter().find(|c| {
                c.get("address_id").and_then(Value::as_str) == Some(binding.address_id.as_str())
                    && c.get("listener")
                        .and_then(Value::as_str)
                        .and_then(|l| l.parse().ok())
                        == recorded
            })
        })
        .and_then(|c| {
            let outcome = serde_json::from_value(c.get("outcome")?.clone()).ok()?;
            let received: chrono::DateTime<Utc> =
                serde_json::from_value(c.get("received_at")?.clone()).ok()?;
            Some(InsideCheck {
                outcome,
                message: c
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                minutes_ago: (now - received).num_minutes().max(0),
            })
        });
    PrivateFacts {
        tailnet_users: None,
        worker,
        bound,
        tailscale,
        inside,
        tailnet: None,
    }
}

/// A worker's last tailscaled report (ADR 065 D2) and how many minutes old
/// it is. `None` when it never sent one, or sent one this version cannot
/// read.
pub fn tailscale_report_of(
    row: &node_public_ingress::Model,
    now: chrono::DateTime<Utc>,
) -> Option<(TailscaleReport, i64)> {
    let value = row.tailscale.as_ref()?;
    let report: TailscaleReport = serde_json::from_value(value.clone()).ok()?;
    let received: chrono::DateTime<Utc> = value
        .get("received_at")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(row.updated_at);
    Some((report, (now - received).num_minutes().max(0)))
}

/// What the control plane knows of `node_id` serving `binding` through
/// tailscaled (ADR 065 D5): its last report, the address's Serve entry
/// and the worker's inside check of it.
pub fn tailnet_facts_of(
    binding: &PrivateBinding,
    node_id: i32,
    node: Option<&nodes::Model>,
    row: Option<&node_public_ingress::Model>,
    entry: Option<&tailnet_serve_entries::Model>,
    now: chrono::DateTime<Utc>,
) -> PrivateFacts {
    let worker = node
        .map(|n| n.name.clone())
        .unwrap_or_else(|| format!("node {node_id}"));
    let report = row.and_then(|r| tailscale_report_of(r, now));
    let bound = match (node, &report) {
        (None, _) => Err(format!("{worker} is no longer part of this cluster.")),
        (Some(n), _) if n.status != "active" => Err(format!(
            "{worker} is {}. Bring it back, or make the address reachable on another worker.",
            n.status
        )),
        (_, None) => Err(format!("{worker} has not reported on Tailscale yet.")),
        _ => Ok(()),
    };
    let (report, minutes_ago) = report.unwrap_or_default();
    PrivateFacts {
        tailnet_users: None,
        worker,
        bound,
        tailscale: true,
        inside: None,
        tailnet: Some(TailnetFacts {
            report,
            minutes_ago,
            entry: entry
                .filter(|e| e.address_id == binding.address_id)
                .map(|e| ServeEntryState {
                    entry_id: e.id,
                    hostname: e.hostname.clone(),
                    removing: e.state == tailnet_serve_entries::STATE_REMOVING,
                    report: e.report.clone(),
                    detail: e.report_detail.clone(),
                }),
            service: None,
        }),
    }
}

/// ADR 064 D9: how visitors reach each address of a project's environments.
pub struct WaysIn {
    pub db: Arc<DatabaseConnection>,
    pub connectors: Arc<IngressConnectorService>,
    pub config: Arc<ConfigService>,
}

#[async_trait]
impl EnvironmentWaysIn for WaysIn {
    async fn ways_in(
        &self,
        project_id: i32,
        environment_id: Option<i32>,
    ) -> Result<Vec<AddressWayIn>, WaysInError> {
        let failed = |reason: String| WaysInError { project_id, reason };
        let preview_domain = self
            .config
            .get_settings()
            .await
            .map_err(|e| failed(e.to_string()))?
            .preview_domain;
        let mut query = environments::Entity::find()
            .filter(environments::Column::ProjectId.eq(project_id))
            .filter(environments::Column::DeletedAt.is_null());
        if let Some(id) = environment_id {
            query = query.filter(environments::Column::Id.eq(id));
        }
        let envs = query
            .all(self.db.as_ref())
            .await
            .map_err(|e| failed(e.to_string()))?;
        let env_ids: Vec<i32> = envs.iter().map(|e| e.id).collect();
        let mut pairs: Vec<(i32, String)> = Vec::new();
        let expand = |domain: &str| expand_environment_domain(domain, &preview_domain);
        for env in &envs {
            if !preview_domain.trim().is_empty() && !env.subdomain.is_empty() {
                pairs.push((env.id, expand(&env.subdomain)));
            }
        }
        for domain in environment_domains::Entity::find()
            .filter(environment_domains::Column::EnvironmentId.is_in(env_ids.clone()))
            .all(self.db.as_ref())
            .await
            .map_err(|e| failed(e.to_string()))?
        {
            pairs.push((domain.environment_id, expand(&domain.domain)));
        }
        for domain in project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::EnvironmentId.is_in(env_ids))
            .all(self.db.as_ref())
            .await
            .map_err(|e| failed(e.to_string()))?
        {
            if domain.redirect_to.is_none() && !domain.domain.starts_with("*.") {
                pairs.push((
                    domain.environment_id,
                    domain.domain.trim_end_matches('.').to_ascii_lowercase(),
                ));
            }
        }
        pairs.retain(|(_, address)| !is_local_only(address));
        pairs.sort();
        pairs.dedup();
        let behind_proxy = self
            .behind_proxy_nodes(&envs)
            .await
            .map_err(|e| failed(e.to_string()))?;
        let hosts: Vec<String> = pairs.iter().map(|(_, a)| a.clone()).collect();
        let views: HashMap<String, (String, Option<String>)> = self
            .connectors
            .hostname_views(&hosts)
            .await
            .map_err(|e| failed(e.to_string()))?
            .into_iter()
            .map(|v| (v.hostname, (v.state, v.connector_name)))
            .collect();
        Ok(pairs
            .into_iter()
            .map(|(environment_id, address)| {
                let way_in = match views.get(&address) {
                    Some((state, Some(name))) if state == "published" || state == "pending" => {
                        WayInKind::Tunnel { name: name.clone() }
                    }
                    _ => match behind_proxy.get(&environment_id) {
                        Some(node) => WayInKind::BehindProxy { node: node.clone() },
                        None => WayInKind::Direct,
                    },
                };
                AddressWayIn {
                    environment_id,
                    address,
                    way_in,
                }
            })
            .collect())
    }
}

impl WaysIn {
    /// Per environment, a worker running it whose public ingress is
    /// `behind_proxy` (ADR 058): visitors arrive through the operator's load
    /// balancer.
    async fn behind_proxy_nodes(
        &self,
        envs: &[environments::Model],
    ) -> Result<HashMap<i32, String>, sea_orm::DbErr> {
        let db = self.db.as_ref();
        let proxied: HashMap<i32, String> = {
            let rows = node_public_ingress::Entity::find()
                .filter(node_public_ingress::Column::Mode.eq("behind_proxy"))
                .all(db)
                .await?;
            if rows.is_empty() {
                return Ok(HashMap::new());
            }
            nodes::Entity::find()
                .filter(nodes::Column::Id.is_in(rows.iter().map(|r| r.node_id)))
                .all(db)
                .await?
                .into_iter()
                .map(|n| (n.id, n.name))
                .collect()
        };
        let mut found = HashMap::new();
        for env in envs {
            let Some(deployment_id) = env.current_deployment_id else {
                continue;
            };
            let node = deployment_containers::Entity::find()
                .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
                .filter(deployment_containers::Column::DeletedAt.is_null())
                .all(db)
                .await?
                .into_iter()
                .filter_map(|c| c.node_id)
                .find_map(|id| proxied.get(&id).cloned());
            if let Some(node) = node {
                found.insert(env.id, node);
            }
        }
        Ok(found)
    }
}

/// ADR 064 D9 on the tunnel side: a hostname is not moved onto a tunnel
/// while an IP allow list of only private ranges governs its environment;
/// and (ADR 065 D9) a Cloudflare Access address is never taken off one.
#[async_trait]
impl TunnelMoveGuard for WaysIn {
    async fn check_move_off(&self, host: &str) -> Result<(), String> {
        let db = self.db.as_ref();
        let unreadable =
            |e: sea_orm::DbErr| format!("Temps could not check who {host} is for: {e}");
        let access = temps_entities::audience::GATE_CLOUDFLARE_ACCESS;
        let custom = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .filter(
                project_custom_domains::Column::Audience.eq(temps_entities::audience::SIGNED_IN),
            )
            .filter(project_custom_domains::Column::Gate.eq(access))
            .count(db)
            .await
            .map_err(unreadable)?;
        let preview_domain = self
            .config
            .get_settings()
            .await
            .map(|s| s.preview_domain)
            .unwrap_or_default();
        let environment = environment_domains::Entity::find()
            .filter(
                environment_domains::Column::Domain.is_in(names_with_preview_labels(
                    &[host.to_string()],
                    &preview_domain,
                )),
            )
            .filter(environment_domains::Column::Audience.eq(temps_entities::audience::SIGNED_IN))
            .filter(environment_domains::Column::Gate.eq(access))
            .count(db)
            .await
            .map_err(unreadable)?;
        if custom + environment > 0 {
            return Err(ACCESS_TUNNEL_ONLY.to_string());
        }
        Ok(())
    }

    async fn check_move(&self, host: &str, tunnel: &str) -> Result<(), String> {
        let db = self.db.as_ref();
        let unreadable = |e: sea_orm::DbErr| {
            format!("Temps could not check the IP access rules of {host}'s environment: {e}")
        };
        let mut targets: Vec<(i32, i32)> = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq(host))
            .all(db)
            .await
            .map_err(unreadable)?
            .into_iter()
            .map(|d| (d.project_id, d.environment_id))
            .collect();
        // Environment domains and generated hostnames may be stored as the
        // label under the preview domain.
        let preview_domain = self
            .config
            .get_settings()
            .await
            .map(|s| s.preview_domain)
            .unwrap_or_default();
        let mut names = vec![host.to_string()];
        let label = preview_label(host, &preview_domain);
        names.extend(label.clone());
        let mut env_ids: Vec<i32> = environment_domains::Entity::find()
            .filter(environment_domains::Column::Domain.is_in(names))
            .all(db)
            .await
            .map_err(unreadable)?
            .into_iter()
            .map(|d| d.environment_id)
            .collect();
        if let Some(label) = label {
            env_ids.extend(
                environments::Entity::find()
                    .filter(environments::Column::Subdomain.eq(label))
                    .filter(environments::Column::DeletedAt.is_null())
                    .all(db)
                    .await
                    .map_err(unreadable)?
                    .into_iter()
                    .map(|e| e.id),
            );
        }
        if !env_ids.is_empty() {
            targets.extend(
                environments::Entity::find()
                    .filter(environments::Column::Id.is_in(env_ids))
                    .all(db)
                    .await
                    .map_err(unreadable)?
                    .into_iter()
                    .map(|e| (e.project_id, e.id)),
            );
        }
        for (project_id, environment_id) in targets {
            if let Some(rule) = private_rule(db, project_id, environment_id)
                .await
                .map_err(unreadable)?
            {
                return Err(format!(
                    "{} The rule is {}. Change or remove it first.",
                    private_allow_list_message(&format!("tunnel `{tunnel}`"), &rule.cidr, host),
                    rule.rule
                ));
            }
        }
        Ok(())
    }
}

/// A `domains` row as the certificate step reads it: name, PEM, expiry and
/// status.
type StoredCertificateRow = (
    String,
    Option<String>,
    Option<chrono::DateTime<chrono::Utc>>,
    String,
);

/// What the certificate step finds for `host` among `rows` (name, PEM,
/// expiry, status): covered when the row the listener serves `host` from
/// ([`served_row`]) is active and [`active_rows_cover`] accepts it, else its
/// own record if it has one, whatever its state, else nothing.
fn certificate_state_of(
    host: &str,
    rows: &[StoredCertificateRow],
    listener: Listener,
    now: chrono::DateTime<chrono::Utc>,
) -> CertificateState {
    let active: Vec<CertificateRow> = served_row(host, rows, listener)
        .into_iter()
        .filter(|(_, _, _, status)| status.starts_with("active"))
        .map(|(domain, certificate, expires, _)| (domain.clone(), certificate.clone(), *expires))
        .collect();
    if active_rows_cover(host, &active, listener, now) {
        CertificateState::Covered
    } else if rows
        .iter()
        .any(|(domain, _, _, _)| domain.eq_ignore_ascii_case(host))
    {
        CertificateState::Recorded
    } else {
        CertificateState::Missing
    }
}

/// The row the listener serves `host` from, in the proxy's order
/// (`tls_cert_loader`): the host's own row whenever it holds a certificate,
/// expired or not; else, on the control plane, the wildcard covering it;
/// else the wildcard named after it when its certificate lists `host`. A
/// valid wildcard never stands in for an expired certificate of the host's
/// own, which is what the listener hands out.
fn served_row<'a>(
    host: &str,
    rows: &'a [StoredCertificateRow],
    listener: Listener,
) -> Option<&'a StoredCertificateRow> {
    let holding = |name: &str| {
        rows.iter()
            .find(|row| row.0.eq_ignore_ascii_case(name) && row.1.is_some())
    };
    if let Some(own) = holding(host) {
        return Some(own);
    }
    if listener != Listener::ControlPlane {
        return None;
    }
    domains::wildcard_covering(host)
        .and_then(|wildcard| holding(&wildcard))
        .or_else(|| {
            domains::base_name_wildcard(host)
                .and_then(|wildcard| holding(&wildcard))
                .filter(|row| {
                    row.1.as_deref().is_some_and(|pem| {
                        temps_core::certificate_names::pem_leaf_lists_dns_name(pem, host)
                    })
                })
        })
}

/// Where `host` stands for the certificate step, read from `db`.
async fn certificate_state_in(
    db: &DatabaseConnection,
    host: &str,
    listener: Listener,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<CertificateState, String> {
    let host = temps_domains::normalize_domain_name(host);
    let rows = certificate_rows_for(db, &host, listener).await?;
    Ok(certificate_state_of(&host, &rows, listener, now))
}

/// The stored rows `certificate_state` judges canonical `host` by: its own,
/// and on the control plane the wildcards that could serve it. Live rows
/// only, each the one row of its name.
///
/// Every row, active or not: one named like `host` that covers nothing is
/// still its record, which the run must not create again.
async fn certificate_rows_for(
    db: &DatabaseConnection,
    host: &str,
    listener: Listener,
) -> Result<Vec<StoredCertificateRow>, String> {
    let mut names = vec![host.to_string()];
    if listener == Listener::ControlPlane {
        names.extend(domains::wildcard_covering(host));
        names.extend(domains::base_name_wildcard(host));
    }
    domains::Entity::find()
        .select_only()
        .column(domains::Column::Domain)
        .column(domains::Column::Certificate)
        .column(domains::Column::ExpirationTime)
        .column(domains::Column::Status)
        .filter(domains::live_named(names))
        .order_by_asc(domains::Column::Id)
        .into_tuple()
        .all(db)
        .await
        .map_err(text)
}

/// A stored certificate row: its name, PEM and expiry.
type CertificateRow = (
    String,
    Option<String>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// Whether the active `domains` rows read for `host` (its own, the wildcard
/// covering it, the wildcard named after it, each with its certificate)
/// cover it for `listener`. On the control plane any of the first two does,
/// the base-name wildcard only when its certificate lists `host`. A worker is
/// never sent a wildcard key, so there only the row named `host` does. A
/// row whose certificate expired by `now` covers nothing.
fn active_rows_cover(
    host: &str,
    rows: &[CertificateRow],
    listener: Listener,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let base_name = domains::base_name_wildcard(host);
    rows.iter().any(|(domain, certificate, expires)| {
        // An `active_renewal_failed` row keeps its status after its
        // certificate expires: an expired one covers nothing.
        if expires.is_some_and(|expires| expires <= now) {
            return false;
        }
        if listener == Listener::Worker {
            return domain.eq_ignore_ascii_case(host);
        }
        Some(domain) != base_name.as_ref()
            || certificate.as_deref().is_some_and(|pem| {
                temps_core::certificate_names::pem_leaf_lists_dns_name(pem, host)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A migrated database and a `DomainService` over it; `None` when no
    /// container runtime is available.
    async fn domains_test_service(
        test_name: &str,
    ) -> Option<(temps_test_utils::TestDatabase, DomainService)> {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error)
                if temps_test_utils::is_container_runtime_unavailable(&error.to_string()) =>
            {
                eprintln!("Docker unavailable; skipping {test_name}: {error}");
                return None;
            }
            Err(error) => panic!("failed to create test database for {test_name}: {error}"),
        };
        let encryption = Arc::new(
            temps_core::EncryptionService::new(
                "0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect("encryption service"),
        );
        let repository = Arc::new(temps_domains::tls::DefaultCertificateRepository::new(
            test_db.db.clone(),
            encryption.clone(),
        ));
        let provider = Arc::new(temps_domains::tls::providers::LetsEncryptProvider::new(
            repository.clone(),
        ));
        let service = DomainService::new(test_db.db.clone(), provider, repository, encryption);
        Some((test_db, service))
    }

    fn domain_row(name: &str) -> temps_entities::domains::ActiveModel {
        use sea_orm::ActiveValue::Set;
        temps_entities::domains::ActiveModel {
            domain: Set(name.to_string()),
            status: Set("pending".to_string()),
            is_wildcard: Set(false),
            verification_method: Set("http-01".to_string()),
            ..Default::default()
        }
    }

    /// A legacy row of `name` the canonical-row migration set aside: a
    /// spelling that differs from the live row's only in case.
    fn superseded_row(name: &str) -> temps_entities::domains::ActiveModel {
        use sea_orm::ActiveValue::Set;
        temps_entities::domains::ActiveModel {
            superseded_at: Set(Some(chrono::Utc::now())),
            ..domain_row(name)
        }
    }

    /// The certificate copy of `row`, linked to it as every writer links one.
    fn acme_certificate(
        row: &temps_entities::domains::Model,
    ) -> temps_entities::tls_acme_certificates::ActiveModel {
        use sea_orm::ActiveValue::Set;
        let name = row.domain.as_str();
        temps_entities::tls_acme_certificates::ActiveModel {
            domain_id: Set(Some(row.id)),
            domain: Set(name.to_string()),
            certificate: Set(format!("cert for {name}")),
            private_key: Set(format!("key for {name}")),
            expires_at: Set(chrono::Utc::now() + chrono::Duration::days(60)),
            issued_at: Set(chrono::Utc::now()),
            ..Default::default()
        }
    }

    async fn row_exists(db: &DatabaseConnection, id: i32) -> bool {
        domains::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("query")
            .is_some()
    }

    async fn certificate_names(db: &DatabaseConnection) -> Vec<String> {
        let mut names: Vec<String> = temps_entities::tls_acme_certificates::Entity::find()
            .all(db)
            .await
            .expect("query")
            .into_iter()
            .map(|c| c.domain)
            .collect();
        names.sort();
        names
    }

    fn undo_result(ok: bool, kept: Option<&str>) -> UndoResult {
        let resource = RunResource::Certificate {
            domain: "myapp.example.com".into(),
            domain_id: None,
        };
        match (ok, kept) {
            (_, Some(why)) => UndoResult::kept(
                resource,
                "Kept the certificate record for myapp.example.com",
                why,
            ),
            (true, None) => UndoResult::done(resource, "Removed the certificate record"),
            (false, None) => UndoResult::failed(
                resource,
                "Removed the certificate record",
                "database is down",
            ),
        }
    }

    /// The resource undo stopped at is named once in the run's error, not
    /// again among what else it could not remove.
    #[test]
    fn a_failed_stop_names_its_resource_once() {
        let why = "Temps could not read the A record for myapp.example.com.";
        let stopped = UndoOutcome {
            results: vec![UndoResult::failed(
                RunResource::Certificate {
                    domain: "myapp.example.com".into(),
                    domain_id: None,
                },
                "Could not undo the certificate record",
                why,
            )],
            stopped: Some(Stop::Failed(why.into())),
        };
        let settled = settle_undo(RunState::Succeeded, &stopped);
        assert_eq!(settled.error, Some(format!("Undo stopped: {why}")));
        assert!(!settled.undone);
    }

    /// A real service on its own database, with no network and no Docker
    /// behind it: enough for undo and decide on journals that only touch
    /// the database.
    async fn reachability_service(
        test_name: &str,
    ) -> Option<(temps_test_utils::TestDatabase, ReachabilityService)> {
        let (test_db, domains) = domains_test_service(test_name).await?;
        let db = test_db.connection_arc();
        let server = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            test_db.database_url.clone(),
            None,
            None,
        )
        .expect("server config");
        let encryption = Arc::new(
            temps_core::EncryptionService::new("0123456789abcdef0123456789abcdef").expect("key"),
        );
        let dns_providers = Arc::new(temps_dns::DnsProviderService::new(
            db.clone(),
            encryption.clone(),
        ));
        let records = Arc::new(temps_dns::ManagedDnsRecordService::new(
            db.clone(),
            dns_providers.clone(),
            encryption.clone(),
        ));
        let deps = ReachabilityDeps {
            db: db.clone(),
            connectors: Arc::new(IngressConnectorService::new(
                db.clone(),
                encryption.clone(),
                dns_providers.clone(),
                records.clone(),
                Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
            )),
            dns_providers,
            records,
            custom_domains: Arc::new(CustomDomainService::new(db.clone())),
            domains: Arc::new(domains),
            config: Arc::new(ConfigService::new(Arc::new(server), db.clone())),
            access: Arc::new(AccessProviderService::new(
                db.clone(),
                encryption,
                Arc::new(temps_routes::access_keys::AccessKeyService::new(db.clone())),
                temps_core::http_client::client(),
            )),
            public_address: Arc::new(NoPublicAddress),
        };
        Some((test_db, ReachabilityService::new(deps)))
    }

    struct NoPublicAddress;

    #[async_trait]
    impl temps_core::server_public_address::ServerPublicAddress for NoPublicAddress {
        async fn detected_public_ip(&self) -> Option<IpAddr> {
            None
        }
    }

    /// A project, an environment and a finished run on it, live at its
    /// address, last changed two days ago.
    async fn seed_run(
        db: &sea_orm::DatabaseConnection,
        state: RunState,
        journal: &[JournalEntry],
    ) -> reachability_runs::Model {
        let (project_id, environment_id) = seed_environment(db, "undo-timestamps").await;
        seed_run_in(db, project_id, environment_id, state, journal, None).await
    }

    /// A project named `slug` and its production environment.
    async fn seed_environment(db: &sea_orm::DatabaseConnection, slug: &str) -> (i32, i32) {
        use sea_orm::{ActiveModelTrait, Set};
        let now = Utc::now();
        let project = projects::ActiveModel {
            name: Set(slug.into()),
            repo_name: Set(slug.into()),
            repo_owner: Set("owner".into()),
            slug: Set(slug.into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/".into()),
            main_branch: Set("main".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            subdomain: Set(format!("{slug}-production")),
            host: Set(String::new()),
            upstreams: Set(Default::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("environment");
        (project.id, environment.id)
    }

    /// A finished run on the environment, live at its address, last changed
    /// two days ago, with `undo` as its earlier undo attempts.
    async fn seed_run_in(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        state: RunState,
        journal: &[JournalEntry],
        undo: Option<Vec<UndoResult>>,
    ) -> reachability_runs::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let then = Utc::now() - chrono::Duration::days(2);
        reachability_runs::ActiveModel {
            project_id: Set(Some(project_id)),
            environment_id: Set(Some(environment_id)),
            kind: Set("apply".into()),
            audience: Set("public".into()),
            address: Set(Some("myapp.example.com".into())),
            option: Set("direct".into()),
            plan_id: Set(None),
            state: Set(state.as_str().to_string()),
            steps: Set(serde_json::json!([])),
            journal: Set(serde_json::to_value(journal).expect("journal")),
            context: Set(serde_json::json!({})),
            undo: Set(undo.map(|u| serde_json::to_value(u).expect("undo"))),
            error: Set(None),
            live_url: Set(Some("https://myapp.example.com".into())),
            created_by: Set(None),
            created_at: Set(then),
            updated_at: Set(then),
            finished_at: Set(Some(then)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("run")
    }

    async fn seed_custom_domain(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        domain: &str,
    ) -> project_custom_domains::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let now = Utc::now();
        project_custom_domains::ActiveModel {
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            domain: Set(domain.into()),
            status: Set("active".into()),
            audience: Set("public".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("custom domain")
    }

    async fn custom_domain_exists(db: &sea_orm::DatabaseConnection, id: i32) -> bool {
        project_custom_domains::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("query")
            .is_some()
    }

    fn attached(id: i32, domain: &str) -> JournalEntry {
        done_entry(
            Intent::CustomDomain {
                domain: domain.into(),
                environment_id: 0,
            },
            RunResource::CustomDomain {
                id,
                domain: domain.into(),
            },
        )
    }

    /// Removal is selected by ownership: an ID proves which address the run
    /// attached, not who owns it now. One moved to another
    /// project since is kept, with why, and an unrelated address with
    /// another ID is untouched.
    #[tokio::test]
    async fn undo_keeps_a_custom_domain_moved_to_another_project() {
        let Some((test_db, service)) =
            reachability_service("undo_keeps_a_custom_domain_moved_to_another_project").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-moved-from").await;
        let (other_project, other_environment) = seed_environment(db, "undo-moved-to").await;
        // Attached by the run, then reassigned (same ID) to another project.
        let moved =
            seed_custom_domain(db, other_project, other_environment, "moved.example.com").await;
        let unrelated =
            seed_custom_domain(db, project_id, environment_id, "other.example.com").await;
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[attached(moved.id, "moved.example.com")],
            None,
        )
        .await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        assert!(
            custom_domain_exists(db, moved.id).await,
            "the moved address was deleted"
        );
        assert!(
            custom_domain_exists(db, unrelated.id).await,
            "an unrelated address was deleted"
        );
        assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
        assert!(attempt.results[0].ok);
        assert!(
            attempt.results[0]
                .kept
                .as_deref()
                .is_some_and(|why| why.contains("moved to another project")),
            "{:?}",
            attempt.results
        );
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
    }

    /// An address already gone when undo detaches it is settled as removed,
    /// and another address with the same name is never touched.
    #[tokio::test]
    async fn undo_settles_an_address_that_was_removed_already() {
        let Some((test_db, service)) =
            reachability_service("undo_settles_an_address_that_was_removed_already").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-gone").await;
        let gone = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        project_custom_domains::Entity::delete_by_id(gone.id)
            .exec(db)
            .await
            .expect("delete");
        // Added again since, under the same name: a different address.
        let again = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[attached(gone.id, "myapp.example.com")],
            None,
        )
        .await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
        assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
        assert!(attempt.results[0].ok && attempt.results[0].kept.is_none());
        assert!(attempt.results[0].label.contains("removed already"));
        assert!(custom_domain_exists(db, again.id).await);
    }

    /// An address renamed since the run attached it is no longer the one the
    /// run made: undo keeps it, saying why.
    #[tokio::test]
    async fn undo_keeps_a_custom_domain_renamed_since() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undo_keeps_a_custom_domain_renamed_since").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-renamed").await;
        let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let mut renamed: project_custom_domains::ActiveModel = made.clone().into();
        renamed.domain = Set("shop.example.com".into());
        renamed.update(db).await.expect("rename");
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[attached(made.id, "myapp.example.com")],
            None,
        )
        .await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        assert!(
            custom_domain_exists(db, made.id).await,
            "the renamed address was deleted"
        );
        assert_eq!(attempt.results.len(), 1, "{:?}", attempt.results);
        assert!(
            attempt.results[0]
                .kept
                .as_deref()
                .is_some_and(|why| why.contains("renamed")),
            "{:?}",
            attempt.results
        );
    }

    /// An undo that read the paused run before a decision was recorded is
    /// refused when it saves, and the decision stays.
    #[tokio::test]
    async fn an_undo_from_before_a_decision_never_overwrites_it() {
        let Some((test_db, service)) =
            reachability_service("an_undo_from_before_a_decision_never_overwrites_it").await
        else {
            return;
        };
        let decided = record_in_conflict();
        let key = decided.key.clone();
        let (_, other) = audience_in_conflict();
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[other, decided]).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );
        let stale = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        service
            .decide(
                project_id,
                environment_id,
                row.id,
                DecideRequest {
                    key: key.clone(),
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("decide");
        let after_decision = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");

        let refused = service.undo_from(environment_id, stale).await;
        assert!(
            matches!(refused, Err(ReachabilityError::Conflict(_))),
            "{refused:?}"
        );
        let now = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(now, after_decision);
        let entry = record_of(&now)
            .journal
            .into_iter()
            .find(|e| e.key == key)
            .expect("the decided entry");
        assert_eq!(entry.undo_decision, Some(Decision::Keep));
    }

    /// An undo that waits on something pending (an agent taking a Serve
    /// entry off) saves the run `recovering` with that journal, so if Temps
    /// stops there the reconciler picks it up and settles it.
    #[tokio::test]
    async fn an_undo_left_waiting_is_picked_up_by_the_reconciler() {
        let Some((test_db, service)) =
            reachability_service("an_undo_left_waiting_is_picked_up_by_the_reconciler").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-waiting").await;
        let serve = serve_being_removed(72);
        let done = JournalEntry {
            state: JournalState::Done,
            deleting: false,
            ..serve.clone()
        };
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[done],
            None,
        )
        .await;
        let sink = UndoSink {
            db: test_db.connection_arc(),
            run_id: row.id,
            seen: Mutex::new((row.state.clone(), row.updated_at)),
        };
        // What undo saves before it stops to wait; Temps stops here.
        super::super::run::JournalSink::save_journal(&sink, &[serve])
            .await
            .expect("save");
        let waiting = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(waiting.state, RunState::Recovering.as_str());

        service.reconcile().await;
        let settled = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(
            settled.state,
            RunState::Undone.as_str(),
            "{:?}",
            settled.error
        );
    }

    /// A Serve entry on worker 9999 for `hostname`, applied by its agent.
    async fn seed_serve_entry(
        db: &sea_orm::DatabaseConnection,
        address_id: &str,
        hostname: &str,
    ) -> tailnet_serve_entries::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let now = Utc::now();
        tailnet_serve_entries::ActiveModel {
            node_id: Set(9_999),
            node_name: Set("homelab".into()),
            address_id: Set(address_id.into()),
            hostname: Set(hostname.into()),
            private_via: Set("tailscale_serve".into()),
            state: Set(tailnet_serve_entries::STATE_ACTIVE.into()),
            report: Set(Some(tailnet_serve_entries::REPORT_APPLIED.into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("serve entry")
    }

    /// Run `run_id`'s reference to Serve entry `entry_id`.
    async fn seed_serve_ref(db: &sea_orm::DatabaseConnection, entry_id: i32, run_id: i32) {
        use sea_orm::{ActiveModelTrait, Set};
        temps_entities::tailnet_serve_refs::ActiveModel {
            entry_id: Set(entry_id),
            run_id: Set(run_id),
            kind: Set("created".into()),
            created_at: Set(Utc::now()),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("serve reference");
    }

    /// The Serve entry `entry_id` a run made for `hostname`, done.
    fn serve_made(entry_id: i32, address_id: &str, hostname: &str) -> JournalEntry {
        serve_made_on(9_999, entry_id, address_id, hostname)
    }

    /// The same, on worker `node_id`.
    fn serve_made_on(
        node_id: i32,
        entry_id: i32,
        address_id: &str,
        hostname: &str,
    ) -> JournalEntry {
        done_entry(
            Intent::TailscaleServe {
                node_id,
                node_name: "homelab".into(),
                address_id: address_id.into(),
                hostname: hostname.into(),
                service: None,
            },
            RunResource::TailscaleServe {
                node_id,
                node_name: "homelab".into(),
                address_id: address_id.into(),
                hostname: hostname.into(),
                entry_id,
                created: true,
            },
        )
    }

    /// ADR 065 D4: an undo whose release of a shared Serve entry committed,
    /// but whose journal save then failed, is retried: the retry still sees
    /// the other setup that uses the entry, and keeps the address and who
    /// it is for.
    #[tokio::test]
    async fn a_retried_undo_keeps_an_address_another_setup_still_serves() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("a_retried_undo_keeps_an_address_another_setup_still_serves")
                .await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-retried").await;
        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let mut private: project_custom_domains::ActiveModel = domain.into();
        private.audience = Set(temps_entities::audience::PRIVATE.into());
        private.private_via = Set(Some("tailscale_serve".into()));
        let domain = private.update(db).await.expect("private");
        let address_id = format!("custom:{}", domain.id);
        let entry = seed_serve_entry(db, &address_id, "myapp.example.com").await;
        let (_, mut audience) = audience_in_conflict();
        audience.state = JournalState::Done;
        audience.conflict = None;
        let first = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                attached(domain.id, "myapp.example.com"),
                audience,
                serve_made(entry.id, &address_id, "myapp.example.com"),
            ],
            None,
        )
        .await;
        let other = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[],
            None,
        )
        .await;
        seed_serve_ref(db, entry.id, first.id).await;
        seed_serve_ref(db, entry.id, other.id).await;

        // The first undo released its reference; saving its journal failed.
        assert!(matches!(
            super::super::serve_entries::release(
                db,
                first.id,
                9_999,
                &address_id,
                Utc::now() - chrono::Duration::minutes(1)
            )
            .await
            .expect("release"),
            super::super::run::ServeRelease::Kept(_)
        ));
        let retried = service
            .undo(project_id, environment_id, first.id)
            .await
            .expect("retry");

        let kept = project_custom_domains::Entity::find_by_id(domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("the shared address was deleted");
        assert_eq!(kept.audience, temps_entities::audience::PRIVATE);
        assert_eq!(kept.private_via.as_deref(), Some("tailscale_serve"));
        for result in &retried.results {
            assert!(result.ok && result.kept.is_some(), "{result:?}");
        }
        assert!(
            retried
                .results
                .iter()
                .any(|r| matches!(r.resource, RunResource::CustomDomain { .. })),
            "{:?}",
            retried.results
        );
    }

    /// An undo planned from a read taken before a resume finished removes
    /// nothing: under its claim it reads the run again, finds it changed,
    /// and is refused before touching anything.
    #[tokio::test]
    async fn an_undo_planned_before_a_resume_finished_removes_nothing() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("an_undo_planned_before_a_resume_finished_removes_nothing").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-stale").await;
        let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Waiting,
            &[attached(made.id, "myapp.example.com")],
            None,
        )
        .await;
        let stale = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        // A resume finishes between that read and the undo's claim.
        let mut resumed: reachability_runs::ActiveModel = row.into();
        resumed.state = Set(RunState::Succeeded.as_str().to_string());
        resumed.error = Set(None);
        resumed.updated_at = Set(Utc::now());
        let resumed = resumed.update(db).await.expect("resumed");

        let refused = service.undo_from(environment_id, stale).await;
        assert!(
            matches!(refused, Err(ReachabilityError::Conflict(_))),
            "{refused:?}"
        );
        assert!(
            custom_domain_exists(db, made.id).await,
            "the address was removed"
        );
        let now = service
            .find_run(project_id, environment_id, resumed.id)
            .await
            .expect("run");
        assert_eq!(now, resumed);
    }

    /// The reconciler never cuts in on an undo before its last save: the
    /// undo holds its environment until then, so after it waited on an agent
    /// (saving the run `recovering`) it still saves, and its results are
    /// there to audit.
    #[tokio::test]
    async fn the_sweep_never_cuts_in_on_an_undo_before_its_last_save() {
        let Some((test_db, mut service)) =
            reachability_service("the_sweep_never_cuts_in_on_an_undo_before_its_last_save").await
        else {
            return;
        };
        let pause = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        service.before_undo_save = Some(pause.clone());
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-sweep").await;
        let entry = seed_serve_entry(db, "custom:50", "homelab.example.ts.net").await;
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[serve_made(entry.id, "custom:50", "homelab.example.ts.net")],
            None,
        )
        .await;
        seed_serve_ref(db, entry.id, row.id).await;

        let (undone, ()) = tokio::join!(service.undo(project_id, environment_id, row.id), async {
            pause.0.notified().await;
            service.reconcile().await;
            pause.1.notify_one();
        });
        let attempt = undone.expect("the undo saved");
        let saved = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(
            saved.state,
            RunState::Recovering.as_str(),
            "{:?}",
            saved.error
        );
        assert!(saved.undo.is_some());
        assert_eq!(attempt.run.state, RunState::Recovering);
    }

    /// An answer to a conflict never lands while undo is removing what the run
    /// made: it is refused, undo saves what it did, and nothing is left for a
    /// resume to carry on without the address.
    #[tokio::test]
    async fn an_answer_is_refused_while_undo_removes_the_address() {
        let Some((test_db, mut service)) =
            reachability_service("an_answer_is_refused_while_undo_removes_the_address").await
        else {
            return;
        };
        let pause = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
        service.before_undo_save = Some(pause.clone());
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "answer-during-undo").await;
        let host = "myapp.example.com";
        let made = seed_custom_domain(db, project_id, environment_id, host).await;
        // The address is attached; its record changed before Temps wrote it.
        let record = Intent::DnsRecord {
            hostname: host.into(),
            label: "myapp".into(),
            record_type: "A".into(),
        };
        let conflict = JournalEntry {
            state: JournalState::Conflict,
            unwritten: true,
            conflict: Some("A 198.51.100.7".into()),
            ..JournalEntry::pending(record.key(0), record, Utc::now())
        };
        let key = conflict.key.clone();
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Conflict,
            &[
                done_entry(
                    Intent::CustomDomain {
                        domain: host.into(),
                        environment_id,
                    },
                    RunResource::CustomDomain {
                        id: made.id,
                        domain: host.into(),
                    },
                ),
                conflict,
            ],
            None,
        )
        .await;

        let (undone, answered) =
            tokio::join!(service.undo(project_id, environment_id, row.id), async {
                pause.0.notified().await;
                assert!(!custom_domain_exists(db, made.id).await);
                let answered = service
                    .decide(
                        project_id,
                        environment_id,
                        row.id,
                        DecideRequest {
                            key: key.clone(),
                            decision: Decision::Overwrite,
                        },
                    )
                    .await;
                pause.1.notify_one();
                answered
            });
        assert!(
            matches!(&answered, Err(ReachabilityError::Conflict(why)) if why.contains("undo")),
            "{answered:?}"
        );
        let attempt = undone.expect("the undo saved");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
        assert!(attempt.results.iter().any(|r| r.ok));
        let saved = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(saved.state, RunState::Undone.as_str());
    }

    /// The reconciler saves a recovery only over the version it read: an
    /// undo or decision saved meanwhile stays as it was saved.
    #[tokio::test]
    async fn the_sweep_never_saves_over_a_run_changed_after_it_read_it() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("the_sweep_never_saves_over_a_run_changed_after_it_read_it").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "sweep-stale").await;
        let read = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Undoing,
            &[serve_being_removed(71)],
            Some(Vec::new()),
        )
        .await;
        let mut changed: reachability_runs::ActiveModel = read.clone().into();
        changed.state = Set(RunState::UndoPaused.as_str().to_string());
        changed.error = Set(Some("Undo stopped: saved by an undo".into()));
        changed.updated_at = Set(Utc::now());
        let changed = changed.update(db).await.expect("changed");

        service.recover(read).await;
        let now = service
            .find_run(project_id, environment_id, changed.id)
            .await
            .expect("run");
        assert_eq!(now, changed);
    }

    /// A resume planned from a read taken before an undo finished never
    /// reopens the undone run: under its claim the switch to running is
    /// made only over that read, so it is refused, and the undo's results
    /// and the removed address stay as the undo left them.
    #[tokio::test]
    async fn a_resume_planned_before_an_undo_finished_never_reopens_it() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("a_resume_planned_before_an_undo_finished_never_reopens_it").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "resume-stale").await;
        let made = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Waiting,
            &[attached(made.id, "myapp.example.com")],
            None,
        )
        .await;
        let mut resumable: reachability_runs::ActiveModel = row.into();
        resumable.context = Set(serde_json::json!({
            "run_id": 0, // resume sets the run's own
            "project_id": project_id,
            "environment_id": environment_id,
            "environment_name": "production",
            "option": "direct_manual_dns",
            "address": "myapp.example.com",
            "steps": [],
            "tunnel": null,
            "new_tunnel": null,
            "direct": null,
            "acme_email": null,
        }));
        let row = resumable.update(db).await.expect("context");
        let stale = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");

        // An undo finishes between that read and the resume's claim.
        let removed = RunResource::CustomDomain {
            id: made.id,
            domain: "myapp.example.com".into(),
        };
        project_custom_domains::Entity::delete_by_id(made.id)
            .exec(db)
            .await
            .expect("removed");
        let mut undone: reachability_runs::ActiveModel = row.into();
        undone.state = Set(RunState::Undone.as_str().to_string());
        undone.journal = Set(serde_json::to_value(vec![JournalEntry {
            state: JournalState::Absent,
            ..attached(made.id, "myapp.example.com")
        }])
        .expect("journal"));
        undone.undo = Set(Some(
            serde_json::to_value(vec![UndoResult::done(removed, "Removed myapp.example.com")])
                .expect("undo"),
        ));
        undone.live_url = Set(None);
        undone.updated_at = Set(Utc::now());
        let undone = undone.update(db).await.expect("undone");

        let scope = service
            .scope(project_id, environment_id)
            .await
            .expect("scope");
        let refused = service
            .resume_from(&scope, stale, ResumeRequest::default())
            .await;
        assert!(
            matches!(refused, Err(ReachabilityError::Conflict(_))),
            "{refused:?}"
        );
        let now = service
            .find_run(project_id, environment_id, undone.id)
            .await
            .expect("run");
        assert_eq!(now, undone);
        assert!(!custom_domain_exists(db, made.id).await);
        let attached_again = project_custom_domains::Entity::find()
            .filter(project_custom_domains::Column::Domain.eq("myapp.example.com"))
            .count(db)
            .await
            .expect("count");
        assert_eq!(attached_again, 0);
    }

    /// ADR 065 D4: after the app moved, a second setup serves the same
    /// address through the same Service from another worker. Undoing the
    /// first, whose own worker's entry is gone, keeps the Service, and the
    /// address with who it is for: the other worker still answers for it.
    #[tokio::test]
    async fn undo_keeps_an_address_another_worker_still_serves() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undo_keeps_an_address_another_worker_still_serves").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-moved").await;
        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let mut private: project_custom_domains::ActiveModel = domain.into();
        private.audience = Set(temps_entities::audience::PRIVATE.into());
        private.private_via = Set(Some("tailscale_service".into()));
        private.private_service = Set(Some("svc:myapp".into()));
        let domain = private.update(db).await.expect("private");
        let address_id = format!("custom:{}", domain.id);
        // The second worker's entry, for the same address and Service.
        let now = Utc::now();
        let second_worker = tailnet_serve_entries::ActiveModel {
            node_id: Set(8_888),
            node_name: Set("worker-2".into()),
            address_id: Set(address_id.clone()),
            hostname: Set("myapp.example.com".into()),
            private_via: Set("tailscale_service".into()),
            service_name: Set(Some("svc:myapp".into())),
            tailnet: Set(Some("example.ts.net".into())),
            state: Set(tailnet_serve_entries::STATE_ACTIVE.into()),
            report: Set(Some(tailnet_serve_entries::REPORT_APPLIED.into())),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("second worker's entry");
        let (_, mut audience) = audience_in_conflict();
        audience.state = JournalState::Done;
        audience.conflict = None;
        let tailscale_service = done_entry(
            Intent::TailscaleService {
                tailnet: "example.ts.net".into(),
                name: "svc:myapp".into(),
                marker: "temps:install:1".into(),
            },
            RunResource::TailscaleService {
                tailnet: "example.ts.net".into(),
                name: "svc:myapp".into(),
                created: true,
                creator_run_id: 1,
                definition: ServiceDefinition::default(),
            },
        );
        // The first worker's entry was taken off and is gone.
        let first_worker = JournalEntry {
            state: JournalState::Absent,
            ..serve_made(999_999, &address_id, "myapp.example.com")
        };
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                attached(domain.id, "myapp.example.com"),
                audience,
                tailscale_service,
                first_worker,
            ],
            None,
        )
        .await;
        // The later setup that moved it there references that entry.
        let later = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[],
            None,
        )
        .await;
        seed_serve_ref(db, second_worker.id, later.id).await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        let kept = project_custom_domains::Entity::find_by_id(domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("the address the second worker serves was deleted");
        assert_eq!(kept.audience, temps_entities::audience::PRIVATE);
        assert_eq!(kept.private_service.as_deref(), Some("svc:myapp"));
        for result in &attempt.results {
            assert!(result.ok && result.kept.is_some(), "{result:?}");
        }
        assert!(
            attempt
                .results
                .iter()
                .any(|r| matches!(r.resource, RunResource::CustomDomain { .. })),
            "{:?}",
            attempt.results
        );
    }

    /// A Serve entry `earlier` made the day before, on `node_id`, for
    /// `hostname`: an earlier setup's.
    async fn seed_earlier_setup(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        node_id: i32,
        address_id: &str,
        hostname: &str,
    ) -> tailnet_serve_entries::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let earlier = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[],
            None,
        )
        .await;
        let mut entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, address_id, hostname).await.into();
        entry.node_id = Set(node_id);
        let entry = entry.update(db).await.expect("its worker");
        temps_entities::tailnet_serve_refs::ActiveModel {
            entry_id: Set(entry.id),
            run_id: Set(earlier.id),
            kind: Set("created".into()),
            created_at: Set(Utc::now() - chrono::Duration::days(1)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("its reference");
        entry
    }

    /// A run started now, after the earlier setup, with `journal`.
    async fn seed_run_started_now(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        journal: &[JournalEntry],
    ) -> reachability_runs::Model {
        use sea_orm::{ActiveModelTrait, Set};
        let row = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Failed,
            journal,
            None,
        )
        .await;
        let mut now: reachability_runs::ActiveModel = row.into();
        now.created_at = Set(Utc::now());
        now.update(db).await.expect("started now")
    }

    /// ADR 065 D6: an address an earlier setup serves only to listed
    /// tailnet users, which a failed plan opened to the whole tailnet, gets
    /// its list back when that plan is rolled back: an entry the earlier
    /// setup made never keeps the address wider than it was.
    #[tokio::test]
    async fn undoing_a_plan_puts_back_who_an_earlier_setup_admitted() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undoing_a_plan_puts_back_who_an_earlier_setup_admitted").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-narrow").await;
        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let address_id = format!("custom:{}", domain.id);
        seed_earlier_setup(
            db,
            project_id,
            environment_id,
            9_999,
            &address_id,
            "myapp.example.com",
        )
        .await;
        let listed = AddressAudience {
            audience: Audience::TailnetUsers,
            private_via: Some("tailscale_serve".into()),
            principals: vec![
                temps_core::tailnet::TailnetPrincipal::parse("alice@example.com").expect("login"),
            ],
            ..AddressAudience::default()
        };
        let whole_tailnet = AddressAudience {
            audience: Audience::Private,
            private_via: Some("tailscale_serve".into()),
            ..AddressAudience::default()
        };
        // What the failed plan left: the whole tailnet, no list.
        let mut opened: project_custom_domains::ActiveModel = domain.into();
        opened.audience = Set(temps_entities::audience::PRIVATE.into());
        opened.private_via = Set(Some("tailscale_serve".into()));
        opened.update(db).await.expect("opened");
        let audience = RunResource::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: listed.clone(),
            after: whole_tailnet.clone(),
        };
        let row = seed_run_started_now(
            db,
            project_id,
            environment_id,
            &[done_entry(
                Intent::AddressAudience {
                    hostname: "myapp.example.com".into(),
                    before: listed.clone(),
                    after: whole_tailnet,
                },
                audience.clone(),
            )],
        )
        .await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        let result = attempt
            .results
            .iter()
            .find(|r| r.resource == audience)
            .expect("the audience's result");
        assert!(result.ok && result.kept.is_none(), "{result:?}");
        let now = project_custom_domains::Entity::find_by_id(
            address_id
                .trim_start_matches("custom:")
                .parse::<i32>()
                .expect("id"),
        )
        .one(db)
        .await
        .expect("read")
        .expect("address");
        assert_eq!(now.audience, temps_entities::audience::TAILNET_USERS);
        assert_eq!(
            super::super::principals::load(db, &address_id)
                .await
                .expect("principals"),
            listed.principals
        );
    }

    /// Undoing a move to another worker, once that worker's entry is gone,
    /// binds the address to the worker it had before, whose earlier setup
    /// still serves it: never to the worker it moved to.
    #[tokio::test]
    async fn undoing_a_move_binds_the_address_to_its_earlier_worker() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undoing_a_move_binds_the_address_to_its_earlier_worker").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-move").await;
        let first = seed_worker(db, "worker-1", "10.100.0.11").await;
        let second = seed_worker(db, "worker-2", "10.100.0.12").await;
        worker_says(db, first.id, &able_to_serve(), 0).await;
        worker_says(db, second.id, &able_to_serve(), 0).await;
        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let address_id = format!("custom:{}", domain.id);
        seed_earlier_setup(
            db,
            project_id,
            environment_id,
            first.id,
            &address_id,
            "myapp.example.com",
        )
        .await;
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_via: Some("tailscale_serve".into()),
            private_node_id: Some(node),
            ..AddressAudience::default()
        };
        // Moved to the second worker.
        let mut moved: project_custom_domains::ActiveModel = domain.clone().into();
        moved.audience = Set(temps_entities::audience::PRIVATE.into());
        moved.private_via = Set(Some("tailscale_serve".into()));
        moved.private_node_id = Set(Some(second.id));
        moved.update(db).await.expect("moved");
        let audience = RunResource::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: on(first.id),
            after: on(second.id),
        };
        // The second worker's entry was taken off and is gone.
        let second_worker = JournalEntry {
            state: JournalState::Absent,
            ..serve_made(999_999, &address_id, "myapp.example.com")
        };
        let row = seed_run_started_now(
            db,
            project_id,
            environment_id,
            &[
                done_entry(
                    Intent::AddressAudience {
                        hostname: "myapp.example.com".into(),
                        before: on(first.id),
                        after: on(second.id),
                    },
                    audience.clone(),
                ),
                second_worker,
            ],
        )
        .await;

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        let result = attempt
            .results
            .iter()
            .find(|r| r.resource == audience)
            .expect("the audience's result");
        assert!(result.ok && result.kept.is_none(), "{result:?}");
        let now = project_custom_domains::Entity::find_by_id(domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("address");
        assert_eq!(now.private_node_id, Some(first.id));
    }

    /// A move from worker A to B that paused before changing anything: while
    /// it waited, another setup started using A's entry. Resumed, the move
    /// bound the address to B. That setup came before the move changed the
    /// address, so it does not depend on the move: undo binds the address
    /// back to A, judging by when the move changed it, never by when the run
    /// was created.
    #[tokio::test]
    async fn undoing_a_resumed_move_puts_back_a_binding_a_setup_from_its_pause_uses() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) = reachability_service(
            "undoing_a_resumed_move_puts_back_a_binding_a_setup_from_its_pause_uses",
        )
        .await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-resumed").await;
        let first = seed_worker(db, "worker-1", "10.100.0.11").await;
        let second = seed_worker(db, "worker-2", "10.100.0.12").await;
        worker_says(db, first.id, &able_to_serve(), 0).await;
        worker_says(db, second.id, &able_to_serve(), 0).await;
        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let address_id = format!("custom:{}", domain.id);
        let on_first = seed_earlier_setup(
            db,
            project_id,
            environment_id,
            first.id,
            &address_id,
            "myapp.example.com",
        )
        .await;
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_via: Some("tailscale_serve".into()),
            private_node_id: Some(node),
            ..AddressAudience::default()
        };
        // The move to the second worker, resumed an hour ago.
        let mut moved: project_custom_domains::ActiveModel = domain.clone().into();
        moved.audience = Set(temps_entities::audience::PRIVATE.into());
        moved.private_via = Set(Some("tailscale_serve".into()));
        moved.private_node_id = Set(Some(second.id));
        moved.update(db).await.expect("moved");
        let mut on_second: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &address_id, "myapp.example.com")
                .await
                .into();
        on_second.node_id = Set(second.id);
        on_second.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
        let on_second = on_second.update(db).await.expect("its worker");
        let changed = Utc::now() - chrono::Duration::hours(1);
        let at = |entry: JournalEntry| JournalEntry {
            at: changed,
            pending_since: Some(changed),
            ..entry
        };
        let audience = RunResource::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: on(first.id),
            after: on(second.id),
        };
        let row = seed_run_started_now(
            db,
            project_id,
            environment_id,
            &[
                at(done_entry(
                    Intent::AddressAudience {
                        hostname: "myapp.example.com".into(),
                        before: on(first.id),
                        after: on(second.id),
                    },
                    audience.clone(),
                )),
                at(serve_made_on(
                    second.id,
                    on_second.id,
                    &address_id,
                    "myapp.example.com",
                )),
            ],
        )
        .await;
        // Created three hours ago, before it paused.
        let mut created: reachability_runs::ActiveModel = row.into();
        created.created_at = Set(Utc::now() - chrono::Duration::hours(3));
        let row = created.update(db).await.expect("created earlier");
        seed_serve_ref(db, on_second.id, row.id).await;
        // Another setup started using the first worker's entry while the
        // move waited: two hours ago.
        let during = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[],
            None,
        )
        .await;
        temps_entities::tailnet_serve_refs::ActiveModel {
            entry_id: Set(on_first.id),
            run_id: Set(during.id),
            kind: Set("found".into()),
            created_at: Set(Utc::now() - chrono::Duration::hours(2)),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("its reference");

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        let result = attempt
            .results
            .iter()
            .find(|r| r.resource == audience)
            .expect("the audience's result");
        assert!(result.ok && result.kept.is_none(), "{result:?}");
        let now = project_custom_domains::Entity::find_by_id(domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("address");
        assert_eq!(now.private_node_id, Some(first.id));
    }

    /// A hostname project A attached and lost (deleted), then project B
    /// attached and serves through Serve on its own worker. Undoing A's run
    /// is about A's address only: it never reports A's gone address as kept
    /// for B's setup, nor names B's worker to A's readers.
    #[tokio::test]
    async fn undoing_a_run_never_reports_another_projects_setup_on_a_reused_hostname() {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        let Some((test_db, service)) = reachability_service(
            "undoing_a_run_never_reports_another_projects_setup_on_a_reused_hostname",
        )
        .await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_a, environment_a) = seed_environment(db, "reused-a").await;
        let (project_b, environment_b) = seed_environment(db, "reused-b").await;
        let theirs = seed_worker(db, "their-worker", "10.100.0.21").await;
        let gone = seed_custom_domain(db, project_a, environment_a, "myapp.example.com").await;
        project_custom_domains::Entity::delete_by_id(gone.id)
            .exec(db)
            .await
            .expect("A's address deleted");
        let taken = seed_custom_domain(db, project_b, environment_b, "myapp.example.com").await;
        let mut entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &format!("custom:{}", taken.id), "myapp.example.com")
                .await
                .into();
        entry.node_id = Set(theirs.id);
        entry.node_name = Set("their-worker".into());
        let entry = entry.update(db).await.expect("their entry");
        let their_run =
            seed_run_in(db, project_b, environment_b, RunState::Succeeded, &[], None).await;
        let changed = Utc::now() - chrono::Duration::hours(1);
        let row = seed_run_started_now(
            db,
            project_a,
            environment_a,
            &[JournalEntry {
                at: changed,
                pending_since: Some(changed),
                ..attached(gone.id, "myapp.example.com")
            }],
        )
        .await;
        // B set its address up after A's run changed A's.
        seed_serve_ref(db, entry.id, their_run.id).await;

        let attempt = service
            .undo(project_a, environment_a, row.id)
            .await
            .expect("undo");
        for result in &attempt.results {
            assert!(result.kept.is_none(), "{result:?}");
            let shown = format!("{result:?}");
            assert!(!shown.contains("their-worker"), "{shown}");
        }
        let stored = reachability_runs::Entity::find_by_id(row.id)
            .one(db)
            .await
            .expect("read")
            .expect("run");
        let stored = format!("{:?} {:?}", stored.undo, stored.error);
        assert!(!stored.contains("their-worker"), "{stored}");
        // B's address and its entry are untouched.
        assert!(project_custom_domains::Entity::find_by_id(taken.id)
            .one(db)
            .await
            .expect("read")
            .is_some());
        assert!(tailnet_serve_entries::Entity::find_by_id(entry.id)
            .one(db)
            .await
            .expect("read")
            .is_some());
    }

    /// A hostname project A attached, then reassigned to project B (the same
    /// row, so the same id A's journal names), which serves it through
    /// Serve on its own worker. Undoing A's run finds the address moved:
    /// B's setup is never consulted, and nothing about it (its worker, its
    /// Serve entry) reaches A's results, error or audit.
    #[tokio::test]
    async fn undoing_a_run_finds_a_reassigned_address_moved_and_never_names_its_new_setup() {
        use sea_orm::{ActiveModelTrait, EntityTrait, Set};
        let Some((test_db, service)) = reachability_service(
            "undoing_a_run_finds_a_reassigned_address_moved_and_never_names_its_new_setup",
        )
        .await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_a, environment_a) = seed_environment(db, "moved-a").await;
        let (project_b, environment_b) = seed_environment(db, "moved-b").await;
        let theirs = seed_worker(db, "their-worker", "10.100.0.21").await;
        let address = seed_custom_domain(db, project_a, environment_a, "myapp.example.com").await;
        let changed = Utc::now() - chrono::Duration::hours(1);
        let row = seed_run_started_now(
            db,
            project_a,
            environment_a,
            &[JournalEntry {
                at: changed,
                pending_since: Some(changed),
                ..attached(address.id, "myapp.example.com")
            }],
        )
        .await;
        // Reassigned to B: the same row, the same id.
        let mut moved: project_custom_domains::ActiveModel = address.clone().into();
        moved.project_id = Set(project_b);
        moved.environment_id = Set(environment_b);
        moved.update(db).await.expect("reassigned to B");
        let mut entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &format!("custom:{}", address.id), "myapp.example.com")
                .await
                .into();
        entry.node_id = Set(theirs.id);
        entry.node_name = Set("their-worker".into());
        let entry = entry.update(db).await.expect("their entry");
        let their_run =
            seed_run_in(db, project_b, environment_b, RunState::Succeeded, &[], None).await;
        // B set it up after A's run changed it.
        seed_serve_ref(db, entry.id, their_run.id).await;

        let attempt = service
            .undo(project_a, environment_a, row.id)
            .await
            .expect("undo");
        let domain = attempt
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::CustomDomain { .. }))
            .expect("the address's result");
        assert_eq!(
            domain.kept.as_deref(),
            Some(super::super::run::ADDRESS_MOVED),
            "{domain:?}"
        );
        for result in &attempt.results {
            let shown = format!("{result:?}");
            assert!(!shown.contains("their-worker"), "{shown}");
        }
        let stored = reachability_runs::Entity::find_by_id(row.id)
            .one(db)
            .await
            .expect("read")
            .expect("run");
        let stored = format!("{:?} {:?}", stored.undo, stored.error);
        assert!(!stored.contains("their-worker"), "{stored}");
        // B's address and its entry are untouched.
        let now = project_custom_domains::Entity::find_by_id(address.id)
            .one(db)
            .await
            .expect("read")
            .expect("B's address");
        assert_eq!(
            (now.project_id, now.environment_id),
            (project_b, environment_b)
        );
        assert!(tailnet_serve_entries::Entity::find_by_id(entry.id)
            .one(db)
            .await
            .expect("read")
            .is_some());
    }

    /// A private or tailnet address is inserted already restricted: a run
    /// that stops right after the insert, before its journal records the
    /// row, leaves no public route behind. A tailnet row is inserted with
    /// nobody on its list, so it admits nobody until its list is written.
    #[tokio::test]
    async fn an_address_attached_private_is_never_left_public() {
        use sea_orm::EntityTrait;
        let Some((test_db, service)) =
            reachability_service("an_address_attached_private_is_never_left_public").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "attach-private").await;
        let worker = seed_worker(db, "private-worker", "10.100.0.31").await;
        let ops = service.ops(Some(project_id), Some(environment_id));
        let private = AddressAudience {
            audience: Audience::Private,
            network_range: Some("100.64.0.0/10".into()),
            private_node_id: Some(worker.id),
            private_listener: Some("100.101.102.103".into()),
            ..AddressAudience::default()
        };
        let tailnet = AddressAudience {
            audience: Audience::TailnetUsers,
            ..private.clone()
        };
        for (host, audience, stored) in [
            (
                "private.example.com",
                &private,
                temps_entities::audience::PRIVATE,
            ),
            (
                "tailnet.example.com",
                &tailnet,
                temps_entities::audience::TAILNET_USERS,
            ),
        ] {
            // The run stops here: nothing else is written.
            let id = ops
                .attach_domain(project_id, environment_id, host, Some(audience))
                .await
                .expect("attached");
            let row = project_custom_domains::Entity::find_by_id(id)
                .one(db)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.audience, stored, "{host}");
            assert_eq!(row.private_range.as_deref(), Some("100.64.0.0/10"));
            assert_eq!(row.private_node_id, Some(worker.id));
            assert!(
                super::super::principals::load(db, &private_address_id(true, id))
                    .await
                    .expect("principals")
                    .is_empty(),
                "{host}"
            );
        }
    }

    /// A worker node named `name` at `ip`.
    async fn seed_worker(db: &sea_orm::DatabaseConnection, name: &str, ip: &str) -> nodes::Model {
        use sea_orm::{ActiveModelTrait, Set};
        nodes::ActiveModel {
            name: Set(name.to_string()),
            token_hash: Set("unused".to_string()),
            address: Set(format!("https://{ip}:3100")),
            private_address: Set(ip.to_string()),
            role: Set("worker".to_string()),
            status: Set("online".to_string()),
            labels: Set(serde_json::json!({})),
            capacity: Set(serde_json::json!({})),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("worker")
    }

    /// What the agent of a worker that can serve reports of its Tailscale.
    fn able_to_serve() -> temps_core::tailnet::TailscaleReport {
        temps_core::tailnet::TailscaleReport {
            consent: true,
            root: true,
            state: temps_core::tailnet::TailscaleState::Ready,
            backend_state: Some("Running".into()),
            dns_name: Some("worker.example.ts.net".into()),
            magic_dns: true,
            cert_domains: vec!["worker.example.ts.net".into()],
            ..Default::default()
        }
    }

    /// Worker `node_id`'s last report, received `minutes_ago`.
    async fn worker_says(
        db: &sea_orm::DatabaseConnection,
        node_id: i32,
        report: &temps_core::tailnet::TailscaleReport,
        minutes_ago: i64,
    ) {
        use sea_orm::{ActiveModelTrait, Set};
        node_public_ingress::Entity::delete_by_id(node_id)
            .exec(db)
            .await
            .expect("the report before");
        let at = Utc::now() - chrono::Duration::minutes(minutes_ago);
        node_public_ingress::ActiveModel {
            node_id: Set(node_id),
            http_port: Set(80),
            https_port: Set(443),
            tailscale: Set(Some(serde_json::to_value(report).expect("report"))),
            created_at: Set(at),
            updated_at: Set(at),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("report");
    }

    /// ADR 065 D4: a Serve address moved from worker A to B, then back to A.
    /// Undoing the move to B first takes B's entry away; undoing the move
    /// back then keeps the address on A, which still serves it, instead of
    /// binding it to B, where it would answer nowhere.
    #[tokio::test]
    async fn undoing_a_move_back_never_binds_to_a_worker_gone_since() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undoing_a_move_back_never_binds_to_a_worker_gone_since").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-move-back").await;
        let a = seed_worker(db, "worker-a", "10.100.0.21").await;
        let b = seed_worker(db, "worker-b", "10.100.0.22").await;
        worker_says(db, a.id, &able_to_serve(), 0).await;
        worker_says(db, b.id, &able_to_serve(), 0).await;
        let host = "myapp.example.com";
        let domain = seed_custom_domain(db, project_id, environment_id, host).await;
        let address_id = format!("custom:{}", domain.id);
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_via: Some("tailscale_serve".into()),
            private_node_id: Some(node),
            ..AddressAudience::default()
        };
        let moved = |before: i32, after: i32| {
            done_entry(
                Intent::AddressAudience {
                    hostname: host.into(),
                    before: on(before),
                    after: on(after),
                },
                RunResource::AddressAudience {
                    hostname: host.into(),
                    before: on(before),
                    after: on(after),
                },
            )
        };
        let started = |row: reachability_runs::Model, hours: i64| async move {
            let mut at: reachability_runs::ActiveModel = row.into();
            at.created_at = Set(Utc::now() - chrono::Duration::hours(hours));
            at.update(db).await.expect("started")
        };
        let reference = |entry_id: i32, run_id: i32, minutes: i64| async move {
            temps_entities::tailnet_serve_refs::ActiveModel {
                entry_id: Set(entry_id),
                run_id: Set(run_id),
                kind: Set("created".into()),
                created_at: Set(Utc::now() - chrono::Duration::minutes(minutes)),
                ..Default::default()
            }
            .insert(db)
            .await
            .expect("reference");
        };
        // The first setup, on A.
        let a_entry =
            seed_earlier_setup(db, project_id, environment_id, a.id, &address_id, host).await;
        // The move to B, with B's own entry (its agent wrote nothing, so
        // releasing it removes it at once).
        let mut b_entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &address_id, host).await.into();
        b_entry.node_id = Set(b.id);
        b_entry.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
        let b_entry = b_entry.update(db).await.expect("B's entry");
        let to_b = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                moved(a.id, b.id),
                serve_made_on(b.id, b_entry.id, &address_id, host),
            ],
            None,
        )
        .await;
        let to_b = started(to_b, 12).await;
        reference(b_entry.id, to_b.id, 11 * 60).await;
        // The move back to A, joining A's entry.
        let back = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                moved(b.id, a.id),
                serve_made_on(a.id, a_entry.id, &address_id, host),
            ],
            None,
        )
        .await;
        let back = started(back, 1).await;
        reference(a_entry.id, back.id, 30).await;
        let mut now_on_a: project_custom_domains::ActiveModel = domain.clone().into();
        now_on_a.audience = Set(temps_entities::audience::PRIVATE.into());
        now_on_a.private_via = Set(Some("tailscale_serve".into()));
        now_on_a.private_node_id = Set(Some(a.id));
        now_on_a.update(db).await.expect("on A");

        let first = service
            .undo(project_id, environment_id, to_b.id)
            .await
            .expect("undo the move to B");
        assert!(
            tailnet_serve_entries::Entity::find_by_id(b_entry.id)
                .one(db)
                .await
                .expect("read")
                .is_none(),
            "{:?} {:?}",
            first.run.error,
            first.results
        );
        let attempt = service
            .undo(project_id, environment_id, back.id)
            .await
            .expect("undo the move back");

        let now = project_custom_domains::Entity::find_by_id(domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("address");
        assert_eq!(now.private_node_id, Some(a.id), "{:?}", attempt.results);
        let audience = attempt
            .results
            .iter()
            .find(|r| matches!(r.resource, RunResource::AddressAudience { .. }))
            .expect("the audience's result");
        assert_eq!(
            audience.kept.as_deref(),
            Some(super::super::run::EARLIER_WORKER_GONE),
            "{audience:?}"
        );
        // A still serves it, so it still routes there.
        let a_now = tailnet_serve_entries::Entity::find_by_id(a_entry.id)
            .one(db)
            .await
            .expect("read")
            .expect("A's entry");
        assert_eq!(a_now.state, tailnet_serve_entries::STATE_ACTIVE);
    }

    /// Of two answers to the same conflict made from the same read, only the
    /// first counts: the second is refused and changes nothing.
    #[tokio::test]
    async fn a_second_answer_from_the_same_read_is_refused() {
        let Some((test_db, service)) =
            reachability_service("a_second_answer_from_the_same_read_is_refused").await
        else {
            return;
        };
        // An audience changed since: keeping it settles the undo; restoring
        // it would put the run's `before` back.
        let (_, conflict) = audience_in_conflict();
        let key = conflict.key.clone();
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );
        let read = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");

        service
            .decide_from(
                project_id,
                environment_id,
                read.clone(),
                DecideRequest {
                    key: key.clone(),
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("the first answer");
        let after_first = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        let second = service
            .decide_from(
                project_id,
                environment_id,
                read,
                DecideRequest {
                    key,
                    decision: Decision::Overwrite,
                },
            )
            .await;
        assert!(
            matches!(second, Err(ReachabilityError::Conflict(_))),
            "{second:?}"
        );
        let after_second = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(after_second, after_first);
    }

    /// A `keep` while undoing is reported as kept, in the run and in what
    /// the undo it carries on did.
    #[tokio::test]
    async fn a_keep_decision_reports_what_it_kept() {
        let Some((test_db, service)) =
            reachability_service("a_keep_decision_reports_what_it_kept").await
        else {
            return;
        };
        let conflict = record_in_conflict();
        let key = conflict.key.clone();
        let record = conflict.resource.clone().expect("resource");
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );

        let decided = service
            .decide(
                project_id,
                environment_id,
                row.id,
                DecideRequest {
                    key,
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("decide");
        let results = decided.undo.expect("what the decision settled");
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].resource, record);
        assert_eq!(
            results[0].kept.as_deref(),
            Some("you chose to keep it as it is")
        );
        assert_eq!(decided.run.undo, results);
    }

    /// A restore while undoing is authorized as what it sets in motion: the
    /// audience it puts back is among what undo would then undo.
    #[tokio::test]
    async fn a_restore_is_authorized_as_what_undo_then_undoes() {
        let Some((test_db, service)) =
            reachability_service("a_restore_is_authorized_as_what_undo_then_undoes").await
        else {
            return;
        };
        let (audience, conflict) = audience_in_conflict();
        let key = conflict.key.clone();
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );
        let request = |decision| DecideRequest {
            key: key.clone(),
            decision,
        };

        let restore = service
            .undo_pending_after(
                project_id,
                environment_id,
                row.id,
                &request(Decision::Overwrite),
            )
            .await
            .expect("pending");
        assert_eq!(restore, vec![audience]);
        let keep = service
            .undo_pending_after(project_id, environment_id, row.id, &request(Decision::Keep))
            .await
            .expect("pending");
        assert!(keep.is_empty(), "{keep:?}");
        // Only worked out: nothing was decided.
        let unchanged = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(unchanged.state, RunState::UndoPaused.as_str());
    }

    /// An address the run made private, made signed-in by someone since:
    /// restoring it while undoing makes it public again.
    fn audience_in_conflict() -> (RunResource, JournalEntry) {
        let private = AddressAudience {
            audience: Audience::Private,
            private_node_id: Some(2),
            private_via: Some("tailscale_serve".into()),
            ..AddressAudience::default()
        };
        let audience = RunResource::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: AddressAudience::public(),
            after: private.clone(),
        };
        let intent = Intent::AddressAudience {
            hostname: "myapp.example.com".into(),
            before: AddressAudience::public(),
            after: private,
        };
        let conflict = JournalEntry {
            state: JournalState::Conflict,
            conflict: Some("it is now signed in".into()),
            resource: Some(audience.clone()),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        };
        (audience, conflict)
    }

    /// An address on worker B, moved there from worker A by a run whose
    /// reference to B's Serve entry, which B's agent applied, is the last.
    async fn seed_move_to_b(
        db: &sea_orm::DatabaseConnection,
        project_id: i32,
        environment_id: i32,
        host: &str,
    ) -> SeededMove {
        use sea_orm::{ActiveModelTrait, Set};
        let a = seed_worker(db, "worker-a", "10.100.0.31").await;
        let b = seed_worker(db, "worker-b", "10.100.0.32").await;
        worker_says(db, a.id, &able_to_serve(), 0).await;
        worker_says(db, b.id, &able_to_serve(), 0).await;
        let domain = seed_custom_domain(db, project_id, environment_id, host).await;
        let address_id = format!("custom:{}", domain.id);
        let on = |node: i32| AddressAudience {
            audience: Audience::Private,
            private_via: Some("tailscale_serve".into()),
            private_node_id: Some(node),
            ..AddressAudience::default()
        };
        let mut bound: project_custom_domains::ActiveModel = domain.clone().into();
        bound.audience = Set(temps_entities::audience::PRIVATE.into());
        bound.private_via = Set(Some("tailscale_serve".into()));
        bound.private_node_id = Set(Some(b.id));
        bound.update(db).await.expect("on B");
        let mut entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &address_id, host).await.into();
        entry.node_id = Set(b.id);
        let entry = entry.update(db).await.expect("B's entry");
        let run = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                done_entry(
                    Intent::AddressAudience {
                        hostname: host.into(),
                        before: on(a.id),
                        after: on(b.id),
                    },
                    RunResource::AddressAudience {
                        hostname: host.into(),
                        before: on(a.id),
                        after: on(b.id),
                    },
                ),
                serve_made_on(b.id, entry.id, &address_id, host),
            ],
            None,
        )
        .await;
        seed_serve_ref(db, entry.id, run.id).await;
        SeededMove {
            a,
            b,
            domain,
            address_id,
            entry,
            run,
        }
    }

    struct SeededMove {
        a: nodes::Model,
        b: nodes::Model,
        domain: project_custom_domains::Model,
        address_id: String,
        entry: tailnet_serve_entries::Model,
        run: reachability_runs::Model,
    }

    async fn serve_entry_state(db: &sea_orm::DatabaseConnection, id: i32) -> Option<String> {
        tailnet_serve_entries::Entity::find_by_id(id)
            .one(db)
            .await
            .expect("read")
            .map(|entry| entry.state)
    }

    /// The agent took a `removing` entry off its worker and reported it.
    async fn agent_removes(db: &sea_orm::DatabaseConnection, id: i32) {
        assert_eq!(
            serve_entry_state(db, id).await.as_deref(),
            Some(tailnet_serve_entries::STATE_REMOVING)
        );
        tailnet_serve_entries::Entity::delete_by_id(id)
            .exec(db)
            .await
            .expect("removed");
    }

    /// Undoing `run` stops before Serve entry `entry_id` goes, however often
    /// it is tried, and leaves `domain_id` bound to worker `node_id`.
    async fn undo_leaves_the_entry(
        db: &sea_orm::DatabaseConnection,
        service: &ReachabilityService,
        run: &reachability_runs::Model,
        entry_id: i32,
        domain_id: i32,
        node_id: i32,
    ) {
        for _ in 0..2 {
            let attempt = service
                .undo(
                    run.project_id.expect("project"),
                    run.environment_id.expect("environment"),
                    run.id,
                )
                .await
                .expect("undo answers");
            let error = attempt.run.error.expect("why it stopped");
            assert!(error.contains("it would answer nowhere"), "{error}");
            assert_eq!(
                serve_entry_state(db, entry_id).await.as_deref(),
                Some(tailnet_serve_entries::STATE_ACTIVE),
                "the last entry was taken off"
            );
        }
        let now = project_custom_domains::Entity::find_by_id(domain_id)
            .one(db)
            .await
            .expect("read")
            .expect("address");
        assert_eq!(now.private_node_id, Some(node_id));
    }

    /// Two setups undone oldest first: the first left the address to the move
    /// to worker B, so B's is the last entry serving it. Undoing the move
    /// leaves B serving it and says why; once the address is removed, undo
    /// again finishes.
    #[tokio::test]
    async fn undoing_a_move_after_its_first_setup_never_strands_the_address() {
        let Some((test_db, service)) =
            reachability_service("undoing_a_move_after_its_first_setup").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-last-move").await;
        let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
        let (run, entry) = (&seeded.run, &seeded.entry);
        undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;

        project_custom_domains::Entity::delete_by_id(seeded.domain.id)
            .exec(db)
            .await
            .expect("remove the address");
        service
            .undo(project_id, environment_id, run.id)
            .await
            .expect("undo");
        agent_removes(db, entry.id).await;
        service.reconcile().await;
        let attempt = service
            .undo(project_id, environment_id, run.id)
            .await
            .expect("undo the rest");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
    }

    /// Worker A still has an active Serve entry for an address moved to B,
    /// but does not serve it: its agent reported a conflict or an error, or
    /// has not reported, or its last report says Serve is not ready or is too
    /// old to tell, or A is offline or left the cluster. Undoing the move
    /// never counts on it, so B keeps the only working entry. Applied on a
    /// worker that is up and able to serve, it does count.
    #[tokio::test]
    async fn undo_counts_only_a_worker_that_really_serves_the_address() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undo_counts_only_a_worker_that_really_serves").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-fallback").await;
        let host = "myapp.example.com";
        let seeded = seed_move_to_b(db, project_id, environment_id, host).await;
        let mut on_a: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &seeded.address_id, host).await.into();
        on_a.node_id = Set(seeded.a.id);
        let on_a = on_a.update(db).await.expect("A's entry");
        let report = |report: Option<&str>| {
            let mut row: tailnet_serve_entries::ActiveModel = on_a.clone().into();
            row.report = Set(report.map(str::to_string));
            row
        };
        let (run, entry) = (&seeded.run, &seeded.entry);
        let serves = || async {
            super::super::serve_entries::serving_entry(db, seeded.a.id, host, Utc::now())
                .await
                .expect("read")
                .is_some()
        };

        for said in [
            Some(tailnet_serve_entries::REPORT_CONFLICT),
            Some(tailnet_serve_entries::REPORT_ERROR),
            None,
        ] {
            report(said).update(db).await.expect("report");
            assert!(!serves().await, "{said:?}");
            undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
        }

        report(Some(tailnet_serve_entries::REPORT_APPLIED))
            .update(db)
            .await
            .expect("applied");
        assert!(serves().await);

        // What A's agent last said of the machine's Tailscale, and when.
        let stopped = temps_core::tailnet::TailscaleReport {
            backend_state: Some("Stopped".into()),
            ..able_to_serve()
        };
        for (facts, minutes_ago, why) in [
            (stopped, 0, "Tailscale is stopped there"),
            (able_to_serve(), 21, "the report is too old to tell"),
        ] {
            worker_says(db, seeded.a.id, &facts, minutes_ago).await;
            assert!(!serves().await, "{why}");
            undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
        }
        node_public_ingress::Entity::delete_by_id(seeded.a.id)
            .exec(db)
            .await
            .expect("no report");
        assert!(!serves().await, "it never said it can serve");
        worker_says(db, seeded.a.id, &able_to_serve(), 0).await;
        assert!(serves().await);

        // Offline at once, long before its last report is too old.
        let with_status = |status: &str| {
            let mut row: nodes::ActiveModel = seeded.a.clone().into();
            row.status = Set(status.into());
            row
        };
        with_status("offline").update(db).await.expect("offline");
        assert!(!serves().await, "A is offline");
        undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
        with_status("active").update(db).await.expect("back");
        assert!(serves().await);

        nodes::Entity::delete_by_id(seeded.a.id)
            .exec(db)
            .await
            .expect("A leaves the cluster");
        assert_eq!(
            serve_entry_state(db, on_a.id).await.as_deref(),
            Some(tailnet_serve_entries::STATE_ACTIVE),
            "A's entry outlives it"
        );
        assert!(!serves().await);
        undo_leaves_the_entry(db, &service, run, entry.id, seeded.domain.id, seeded.b.id).await;
    }

    /// Two setups of one address on the same worker, undone oldest first.
    /// The first attached the address and leaves it to the second, which
    /// changed nothing about it. Undoing the second then keeps the entry the
    /// attached address answers through; once the address is removed, undo
    /// again takes the entry off.
    #[tokio::test]
    async fn undoing_two_setups_on_one_worker_oldest_first_keeps_the_address_served() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("undoing_two_setups_on_one_worker").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-same-worker").await;
        let worker = seed_worker(db, "homelab", "10.100.0.33").await;
        let host = "myapp.example.com";
        let domain = seed_custom_domain(db, project_id, environment_id, host).await;
        let address_id = format!("custom:{}", domain.id);
        let mut bound: project_custom_domains::ActiveModel = domain.clone().into();
        bound.audience = Set(temps_entities::audience::PRIVATE.into());
        bound.private_via = Set(Some("tailscale_serve".into()));
        bound.private_node_id = Set(Some(worker.id));
        bound.update(db).await.expect("on the worker");
        let mut entry: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, &address_id, host).await.into();
        entry.node_id = Set(worker.id);
        let entry = entry.update(db).await.expect("entry");
        let made = || serve_made_on(worker.id, entry.id, &address_id, host);
        let mut first_serve = made();
        first_serve.at = Utc::now() - chrono::Duration::hours(1);
        let first = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[
                done_entry(
                    Intent::CustomDomain {
                        domain: host.into(),
                        environment_id,
                    },
                    RunResource::CustomDomain {
                        id: domain.id,
                        domain: host.into(),
                    },
                ),
                first_serve,
            ],
            None,
        )
        .await;
        let second = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Succeeded,
            &[made()],
            None,
        )
        .await;
        seed_serve_ref(db, entry.id, first.id).await;
        seed_serve_ref(db, entry.id, second.id).await;

        let attempt = service
            .undo(project_id, environment_id, first.id)
            .await
            .expect("undo the first");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
        assert!(custom_domain_exists(db, domain.id).await, "the second's");

        undo_leaves_the_entry(db, &service, &second, entry.id, domain.id, worker.id).await;

        project_custom_domains::Entity::delete_by_id(domain.id)
            .exec(db)
            .await
            .expect("remove the address");
        service
            .undo(project_id, environment_id, second.id)
            .await
            .expect("undo the second");
        agent_removes(db, entry.id).await;
    }

    /// An address moved to another project stays bound to its worker. Undoing
    /// the setup that made it leaves both the address and the Serve entry it
    /// answers through, says so, and finishes.
    #[tokio::test]
    async fn undo_leaves_an_address_moved_to_another_project_served() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) = reachability_service("undo_leaves_a_moved_address").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-moved-from").await;
        let (other_project, other_environment) = seed_environment(db, "undo-moved-to").await;
        let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
        let mut moved: project_custom_domains::ActiveModel =
            project_custom_domains::Entity::find_by_id(seeded.domain.id)
                .one(db)
                .await
                .expect("read")
                .expect("address")
                .into();
        moved.project_id = Set(other_project);
        moved.environment_id = Set(other_environment);
        moved.update(db).await.expect("moved");

        let attempt = service
            .undo(project_id, environment_id, seeded.run.id)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
        assert_eq!(
            serve_entry_state(db, seeded.entry.id).await.as_deref(),
            Some(tailnet_serve_entries::STATE_ACTIVE)
        );
        let now = project_custom_domains::Entity::find_by_id(seeded.domain.id)
            .one(db)
            .await
            .expect("read")
            .expect("address");
        assert_eq!(now.private_node_id, Some(seeded.b.id));
    }

    /// An address moved to another project keeps its certificate: undoing
    /// the setup that ordered it deletes neither, while the same undo of an
    /// address still its own deletes both and leaves the neighbour's alone.
    #[tokio::test]
    async fn undo_keeps_the_certificate_of_an_address_moved_to_another_project() {
        use sea_orm::ActiveModelTrait;
        let Some((test_db, service)) =
            reachability_service("undo_keeps_a_moved_address_certificate").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "cert-moved-from").await;
        let (other_project, other_environment) = seed_environment(db, "cert-moved-to").await;
        let mut seeded = Vec::new();
        for host in ["moved.example.com", "own.example.com"] {
            let address = seed_custom_domain(db, project_id, environment_id, host).await;
            let row = domain_row(host).insert(db).await.expect("row").id;
            let entry = |intent: Intent, resource: RunResource| JournalEntry {
                state: JournalState::Done,
                resource: Some(resource),
                ..JournalEntry::pending(intent.key(0), intent, Utc::now())
            };
            let journal = [
                entry(
                    Intent::CustomDomain {
                        domain: host.into(),
                        environment_id,
                    },
                    RunResource::CustomDomain {
                        id: address.id,
                        domain: host.into(),
                    },
                ),
                entry(
                    Intent::Certificate {
                        domain: host.into(),
                    },
                    RunResource::Certificate {
                        domain: host.into(),
                        domain_id: Some(row),
                    },
                ),
            ];
            let run = seed_run_in(
                db,
                project_id,
                environment_id,
                RunState::Succeeded,
                &journal,
                None,
            )
            .await;
            seeded.push((address.id, row, run.id));
        }
        let [(moved, moved_row, moved_run), (own, own_row, own_run)] = seeded[..] else {
            unreachable!()
        };
        move_to_project(db, moved, other_project, other_environment).await;

        for run in [moved_run, own_run] {
            let attempt = service
                .undo(project_id, environment_id, run)
                .await
                .expect("undo");
            assert_eq!(
                attempt.run.state,
                RunState::Undone,
                "{:?}",
                attempt.run.error
            );
        }
        assert!(custom_domain_exists(db, moved).await);
        assert!(row_exists(db, moved_row).await);
        assert!(!custom_domain_exists(db, own).await);
        assert!(!row_exists(db, own_row).await);
    }

    /// Attach `domain_id` to another project, which keeps its worker.
    async fn move_to_project(
        db: &sea_orm::DatabaseConnection,
        domain_id: i32,
        project_id: i32,
        environment_id: i32,
    ) {
        use sea_orm::{ActiveModelTrait, Set};
        project_custom_domains::ActiveModel {
            id: Set(domain_id),
            project_id: Set(project_id),
            environment_id: Set(environment_id),
            ..Default::default()
        }
        .update(db)
        .await
        .expect("moved");
    }

    /// The entry undo left to an address that moved to another project goes
    /// once that project removes the address, though its own setup never made
    /// the entry; until then, and while anything else needs one, every entry
    /// stays.
    #[tokio::test]
    async fn an_entry_left_to_a_moved_address_goes_once_the_address_does() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) = reachability_service("an_entry_left_to_a_moved").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "left-from").await;
        let (other_project, other_environment) = seed_environment(db, "left-to").await;
        let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
        move_to_project(db, seeded.domain.id, other_project, other_environment).await;
        let attempt = service
            .undo(project_id, environment_id, seeded.run.id)
            .await
            .expect("undo");
        assert_eq!(attempt.run.state, RunState::Undone);

        // Another address's entry, whose setup stands though the address is
        // not bound to the worker (yet), and one of an environment's own.
        let neighbour = seed_serve_entry(db, "custom:900001", "other.example.com").await;
        let standing = seed_run_in(
            db,
            other_project,
            other_environment,
            RunState::Succeeded,
            &[],
            None,
        )
        .await;
        seed_serve_ref(db, neighbour.id, standing.id).await;
        let environments = seed_serve_entry(db, "environment:900001", "env.example.com").await;
        let stay = || async {
            for id in [neighbour.id, environments.id] {
                assert_eq!(
                    serve_entry_state(db, id).await.as_deref(),
                    Some(tailnet_serve_entries::STATE_ACTIVE),
                    "an entry something needs went"
                );
            }
        };

        service.reconcile().await;
        assert_eq!(
            serve_entry_state(db, seeded.entry.id).await.as_deref(),
            Some(tailnet_serve_entries::STATE_ACTIVE),
            "the moved address still answers through it"
        );
        stay().await;

        project_custom_domains::Entity::delete_by_id(seeded.domain.id)
            .exec(db)
            .await
            .expect("the other project removes it");
        service.reconcile().await;
        // On its way out: its agent takes it off the worker.
        agent_removes(db, seeded.entry.id).await;
        stay().await;

        // One whose setups are gone with their project counts as unused too.
        let orphan = seed_serve_entry(db, "custom:900002", "gone.example.com").await;
        let mut conflicted: tailnet_serve_entries::ActiveModel =
            seed_serve_entry(db, "custom:900003", "taken.example.com")
                .await
                .into();
        conflicted.report = Set(Some(tailnet_serve_entries::REPORT_CONFLICT.into()));
        let conflicted = conflicted.update(db).await.expect("conflict");
        service.reconcile().await;
        agent_removes(db, orphan.id).await;
        assert_eq!(
            serve_entry_state(db, conflicted.id).await,
            None,
            "its agent wrote nothing, so there is nothing to wait for"
        );
        stay().await;
    }

    /// Renaming an address leaves the entry serving a name nobody has, so
    /// undo takes it off instead of keeping it for the address.
    #[tokio::test]
    async fn undo_takes_off_the_entry_of_an_address_renamed_since() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) = reachability_service("undo_takes_off_a_renamed").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-renamed").await;
        let seeded = seed_move_to_b(db, project_id, environment_id, "myapp.example.com").await;
        let named = |name: &str| project_custom_domains::ActiveModel {
            id: Set(seeded.domain.id),
            domain: Set(name.into()),
            ..Default::default()
        };
        let still_there = || async {
            super::super::serve_entries::address_on(
                db,
                seeded.b.id,
                &seeded.address_id,
                "myapp.example.com",
            )
            .await
            .expect("read")
        };
        // The same name written otherwise is not a rename.
        named("MyApp.example.com.").update(db).await.expect("case");
        assert!(still_there().await);
        named("shop.example.com").update(db).await.expect("renamed");
        assert!(!still_there().await);

        service
            .undo(project_id, environment_id, seeded.run.id)
            .await
            .expect("undo");
        agent_removes(db, seeded.entry.id).await;
    }

    /// An Access app counts as in use while an address of any project or
    /// environment signs people in through it, and not for another app's.
    #[tokio::test]
    async fn an_access_app_is_in_use_while_any_address_signs_in_through_it() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) = reachability_service("an_access_app_is_in_use").await else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "access-in-use").await;
        let provider = |name: &str, account: &str| {
            let now = Utc::now();
            temps_entities::cloudflare_access_providers::ActiveModel {
                name: Set(name.into()),
                account_id: Set(account.into()),
                team_domain: Set("team.cloudflareaccess.com".into()),
                api_token_encrypted: Set("sealed".into()),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
        };
        let one = provider("one", "a").insert(db).await.expect("provider");
        let two = provider("two", "b").insert(db).await.expect("provider");
        // Another token saved for the first one's account.
        let again = provider("again", "a").insert(db).await.expect("provider");
        let in_use = |provider_id: i32, app: &'static str| {
            let access = service.deps.access.clone();
            async move { access.app_in_use(provider_id, app).await.expect("read") }
        };
        assert!(!in_use(one.id, "app-1").await);

        let domain = seed_custom_domain(db, project_id, environment_id, "myapp.example.com").await;
        let gate = |app: Option<&str>| project_custom_domains::ActiveModel {
            id: Set(domain.id),
            audience: Set(if app.is_some() { "signed_in" } else { "public" }.into()),
            gate: Set(app.map(|_| "cloudflare_access".to_string())),
            gate_access_provider_id: Set(app.map(|_| one.id)),
            gate_access_app_id: Set(app.map(str::to_string)),
            gate_access_aud: Set(app.map(|a| format!("aud-{a}"))),
            ..Default::default()
        };
        gate(Some("app-1")).update(db).await.expect("gated");
        assert!(in_use(one.id, "app-1").await);
        assert!(!in_use(one.id, "app-2").await);
        assert!(!in_use(two.id, "app-1").await);
        assert!(in_use(again.id, "app-1").await, "the same account's app");
        assert!(!in_use(again.id, "app-2").await);
        gate(None).update(db).await.expect("public again");
        assert!(!in_use(one.id, "app-1").await);
    }

    /// A removal that failed, then was found already settled by a retry
    /// (which reports nothing for it), no longer shows as failed; one still
    /// to retry does. Once the run is undone, no failure stands.
    #[test]
    fn a_failure_settled_by_a_retry_no_longer_shows() {
        let record = RunResource::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            content: None,
        };
        let other = RunResource::DnsProvider {
            id: 3,
            name: "Cloudflare".into(),
        };
        let entry = |resource: &RunResource, state: JournalState| JournalEntry {
            state,
            resource: Some(resource.clone()),
            ..JournalEntry::pending(
                format!("{resource:?}"),
                Intent::DnsProvider {
                    name: "Cloudflare".into(),
                },
                Utc::now(),
            )
        };
        let failed = vec![
            UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
            UndoResult::failed(other.clone(), "Removed the provider", "still in use"),
        ];
        let journal = [
            entry(&record, JournalState::Absent),
            entry(&other, JournalState::Done),
        ];
        let mut all = failed.clone();
        forget_settled_failures(&mut all, &journal, false);
        assert_eq!(all.len(), 1, "{all:?}");
        assert_eq!(all[0].resource, other);

        let mut all = failed;
        forget_settled_failures(&mut all, &journal, true);
        assert!(all.is_empty(), "{all:?}");
    }

    /// The run shows where each resource stands now: a removal that failed
    /// and later succeeded shows as removed, not as both.
    #[test]
    fn a_later_success_replaces_an_earlier_failure() {
        let record = RunResource::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
            content: None,
        };
        let other = RunResource::DnsProvider {
            id: 3,
            name: "Cloudflare".into(),
        };
        let mut all = vec![
            UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
            UndoResult::failed(other.clone(), "Removed the provider", "still in use"),
        ];
        merge_undo_results(
            &mut all,
            [UndoResult::done(record.clone(), "Removed the record")],
        );
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all.iter().any(|r| r.resource == other && !r.ok));
        assert!(all.iter().any(|r| r.resource == record && r.ok));

        // A row saved before this shows the same.
        let mut row = run_row(serde_json::json!([]), serde_json::json!([]));
        row.undo = Some(
            serde_json::to_value(vec![
                UndoResult::failed(record.clone(), "Removed the record", "the provider is down"),
                UndoResult::done(record.clone(), "Removed the record"),
            ])
            .expect("undo"),
        );
        let shown = run_view(&row).undo;
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].ok);
    }

    /// The Serve entry a paused undo waits on, as recorded before it stopped.
    fn serve_being_removed(entry_id: i32) -> JournalEntry {
        let intent = Intent::TailscaleServe {
            node_id: 9_999,
            node_name: "homelab".into(),
            address_id: "custom:50".into(),
            hostname: "homelab.example.ts.net".into(),
            service: None,
        };
        JournalEntry {
            deleting: true,
            resource: Some(RunResource::TailscaleServe {
                node_id: 9_999,
                node_name: "homelab".into(),
                address_id: "custom:50".into(),
                hostname: "homelab.example.ts.net".into(),
                entry_id,
                created: true,
            }),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        }
    }

    /// Recovery of an undo parked on a Serve removal carries on as an undo:
    /// once the entry is gone the run is left to undo again, never to
    /// resume; when the worker went away, the run asks about the Serve entry
    /// while undoing, and keeping it is accepted.
    #[tokio::test]
    async fn recovering_a_paused_undo_carries_it_on_as_an_undo() {
        use sea_orm::{ActiveModelTrait, Set};
        let Some((test_db, service)) =
            reachability_service("recovering_a_paused_undo_carries_it_on_as_an_undo").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let (project_id, environment_id) = seed_environment(db, "undo-recovery").await;

        // The agent took it off: the row is gone.
        let removed = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Recovering,
            &[serve_being_removed(70)],
            Some(Vec::new()),
        )
        .await;
        service.recover(removed.clone()).await;
        let after = service
            .find_run(project_id, environment_id, removed.id)
            .await
            .expect("run");
        // It was the last of it: undone, no longer live.
        assert_eq!(after.state, RunState::Undone.as_str(), "{:?}", after.error);
        assert_eq!(after.error, None);
        assert_eq!(after.live_url, None);

        // Something older is still to undo: left to undo again, never to
        // resume.
        let older = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Recovering,
            &[
                attached(999_999, "older.example.com"),
                serve_being_removed(71),
            ],
            Some(Vec::new()),
        )
        .await;
        service.recover(older.clone()).await;
        let after = service
            .find_run(project_id, environment_id, older.id)
            .await
            .expect("run");
        assert_eq!(after.state, RunState::Failed.as_str(), "{:?}", after.error);
        assert!(after
            .error
            .as_deref()
            .is_some_and(|e| e.contains("Undo again")));
        assert!(matches!(
            service
                .resume(
                    project_id,
                    environment_id,
                    older.id,
                    ResumeRequest::default()
                )
                .await,
            Err(ReachabilityError::Conflict(_))
        ));

        // The worker left the cluster while removing it: a conflict to
        // decide while undoing.
        let now = Utc::now();
        let entry = tailnet_serve_entries::ActiveModel {
            node_id: Set(9_999),
            node_name: Set("homelab".into()),
            address_id: Set("custom:50".into()),
            hostname: Set("homelab.example.ts.net".into()),
            private_via: Set("tailscale_serve".into()),
            state: Set(tailnet_serve_entries::STATE_REMOVING.into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db)
        .await
        .expect("serve entry");
        let stuck = seed_run_in(
            db,
            project_id,
            environment_id,
            RunState::Recovering,
            &[serve_being_removed(entry.id)],
            Some(Vec::new()),
        )
        .await;
        service.recover(stuck.clone()).await;
        let paused = service
            .find_run(project_id, environment_id, stuck.id)
            .await
            .expect("run");
        assert_eq!(
            paused.state,
            RunState::UndoPaused.as_str(),
            "{:?}",
            paused.error
        );
        assert!(
            paused.error.as_deref().is_some_and(|e| e.contains("Serve")),
            "{:?}",
            paused.error
        );
        let key = record_of(&paused).conflicts()[0].key.clone();
        let decided = service
            .decide(
                project_id,
                environment_id,
                stuck.id,
                DecideRequest {
                    key,
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("keeping it is accepted while undoing");
        assert_eq!(
            decided.run.state,
            RunState::Undone,
            "{:?}",
            decided.run.error
        );
    }

    fn done_entry(intent: Intent, resource: RunResource) -> JournalEntry {
        JournalEntry {
            state: JournalState::Done,
            resource: Some(resource),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        }
    }

    /// A DNS record someone else changed after the run wrote it, waiting
    /// for the user while undoing.
    fn record_in_conflict() -> JournalEntry {
        let intent = Intent::DnsRecord {
            hostname: "myapp.example.com".into(),
            label: "myapp".into(),
            record_type: "A".into(),
        };
        JournalEntry {
            state: JournalState::Conflict,
            conflict: Some("A 198.51.100.7, which this run did not write".into()),
            resource: Some(RunResource::DnsRecord {
                hostname: "myapp.example.com".into(),
                label: "myapp".into(),
                record_type: "A".into(),
                content: Some("203.0.113.5".into()),
            }),
            ..JournalEntry::pending(intent.key(0), intent, Utc::now())
        }
    }

    fn just_now(at: temps_core::DBDateTime) -> bool {
        Utc::now() - at < chrono::Duration::minutes(5)
    }

    /// An undone run shows when it was undone, not when it was set up.
    #[tokio::test]
    async fn an_undone_run_shows_when_it_was_undone() {
        let Some((test_db, service)) =
            reachability_service("an_undone_run_shows_when_it_was_undone").await
        else {
            return;
        };
        // A choice on an address that is no longer here: nothing to put back.
        let journal = [done_entry(
            Intent::HttpPolicy {
                hostname: "gone.example.com".into(),
                before: None,
                after: HttpPolicy::HttpsOnly,
            },
            RunResource::HttpPolicy {
                hostname: "gone.example.com".into(),
                before: None,
                after: HttpPolicy::HttpsOnly,
            },
        )];
        let row = seed_run(test_db.db.as_ref(), RunState::Succeeded, &journal).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );

        let attempt = service
            .undo(project_id, environment_id, row.id)
            .await
            .expect("undo");
        assert_eq!(
            attempt.run.state,
            RunState::Undone,
            "{:?}",
            attempt.run.error
        );
        let saved = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert!(
            just_now(saved.updated_at),
            "updated_at {}",
            saved.updated_at
        );
        assert!(
            saved.finished_at.is_some_and(just_now),
            "finished_at {:?}",
            saved.finished_at
        );
        assert_eq!(saved.live_url, None);
    }

    /// A decision while undoing that settles the last entry finishes the
    /// undo: nothing is left for undo to carry on with, and the run is
    /// undone, no longer live, rather than left failed for good.
    #[tokio::test]
    async fn a_decision_that_settles_the_last_entry_finishes_the_undo() {
        let Some((test_db, service)) =
            reachability_service("a_decision_that_settles_the_last_entry_finishes_the_undo").await
        else {
            return;
        };
        let conflict = record_in_conflict();
        let key = conflict.key.clone();
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &[conflict]).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );

        let decided = service
            .decide(
                project_id,
                environment_id,
                row.id,
                DecideRequest {
                    key,
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("decide");
        assert_eq!(
            decided.run.state,
            RunState::Undone,
            "{:?}",
            decided.run.error
        );
        assert_eq!(decided.run.error, None);
        // Only what the decision itself kept: nothing was left to remove.
        let settled = decided.undo.expect("what the decision settled");
        assert_eq!(settled.len(), 1, "{settled:?}");
        assert!(settled[0].kept.is_some(), "{settled:?}");
        let saved = service
            .find_run(project_id, environment_id, row.id)
            .await
            .expect("run");
        assert_eq!(saved.state, RunState::Undone.as_str());
        assert_eq!(saved.live_url, None);
        assert!(
            just_now(saved.updated_at),
            "updated_at {}",
            saved.updated_at
        );
        assert!(
            saved.finished_at.is_some_and(just_now),
            "finished_at {:?}",
            saved.finished_at
        );
    }

    /// A decision that carries undo on returns what that undo did, so the
    /// request can audit it like an undo.
    #[tokio::test]
    async fn a_decision_that_carries_undo_on_returns_what_it_did() {
        let Some((test_db, service)) =
            reachability_service("a_decision_that_carries_undo_on_returns_what_it_did").await
        else {
            return;
        };
        let provider = RunResource::DnsProvider {
            id: 999_999,
            name: "Cloudflare".into(),
        };
        let conflict = record_in_conflict();
        let key = conflict.key.clone();
        let journal = [
            done_entry(
                Intent::DnsProvider {
                    name: "Cloudflare".into(),
                },
                provider.clone(),
            ),
            conflict,
        ];
        let row = seed_run(test_db.db.as_ref(), RunState::UndoPaused, &journal).await;
        let (project_id, environment_id) = (
            row.project_id.expect("project"),
            row.environment_id.expect("environment"),
        );

        let decided = service
            .decide(
                project_id,
                environment_id,
                row.id,
                DecideRequest {
                    key,
                    decision: Decision::Keep,
                },
            )
            .await
            .expect("decide");
        let results = decided.undo.expect("the undo it carried on");
        // What the decision kept, then what the undo it carried on did.
        assert_eq!(results.len(), 2, "{results:?}");
        assert!(results[0].kept.is_some(), "{results:?}");
        assert_eq!(results[1].resource, provider);
    }

    /// A resource undo kept on purpose settles the run like one it removed:
    /// the run is undone and no longer live, and undo is not offered again.
    /// Only a removal that failed leaves the run to retry.
    #[test]
    fn a_kept_resource_lets_the_run_be_undone() {
        let kept = UndoOutcome {
            results: vec![undo_result(true, Some("recorded before ids were kept"))],
            stopped: None,
        };
        assert_eq!(
            settle_undo(RunState::Succeeded, &kept),
            UndoSettlement {
                state: RunState::Undone,
                error: None,
                undone: true,
            }
        );

        let failed = UndoOutcome {
            results: vec![undo_result(false, None)],
            stopped: None,
        };
        let settled = settle_undo(RunState::Succeeded, &failed);
        assert_eq!(settled.state, RunState::Succeeded);
        assert!(!settled.undone);
        assert!(
            settled
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Undo again")),
            "{settled:?}"
        );
    }

    /// Why undo kept a certificate record, failing unless it kept it.
    fn kept_reason(result: Result<CertificateUndo, String>) -> String {
        match result {
            Ok(CertificateUndo::Kept(reason)) => reason,
            other => panic!("expected the record to be kept, got {other:?}"),
        }
    }

    /// Undo deletes the row its run created, by id, with its certificate,
    /// and nothing else: not a legacy row differing only in case, not a row
    /// created later under the same name after the run's was deleted, and
    /// not the run's row once an imported certificate replaced the one the
    /// run ordered.
    #[tokio::test]
    async fn undo_deletes_only_the_row_its_run_created() {
        use sea_orm::{ActiveModelTrait, ActiveValue::Set};

        let Some((test_db, domains_service)) = domains_test_service("reachability undo").await
        else {
            return;
        };
        let db = test_db.db.as_ref();

        // The run's row and a legacy spelling of the same host, each with a
        // certificate.
        let created = domain_row("app.example.test").insert(db).await.unwrap();
        acme_certificate(&created).insert(db).await.unwrap();
        let legacy = superseded_row("App.Example.TEST").insert(db).await.unwrap();
        acme_certificate(&legacy).insert(db).await.unwrap();

        delete_run_certificate(&domains_service, "App.Example.TEST", Some(created.id))
            .await
            .expect("undo deletes the run's row");
        assert!(!row_exists(db, created.id).await);
        assert!(row_exists(db, legacy.id).await);
        assert_eq!(certificate_names(db).await, vec!["App.Example.TEST"]);
        // Undone again, as a resumed undo would: nothing of the run's is left.
        delete_run_certificate(&domains_service, "App.Example.TEST", Some(created.id))
            .await
            .expect("an undo that already happened is done");
        assert!(row_exists(db, legacy.id).await);

        // A replacement created under the run's name after its row was
        // deleted is not the run's.
        let first = domain_row("shop.example.test").insert(db).await.unwrap();
        domains::Entity::delete_by_id(first.id)
            .exec(db)
            .await
            .unwrap();
        let replacement = domain_row("shop.example.test").insert(db).await.unwrap();
        acme_certificate(&replacement).insert(db).await.unwrap();
        delete_run_certificate(&domains_service, "shop.example.test", Some(first.id))
            .await
            .expect("the run's row is gone already");
        assert!(row_exists(db, replacement.id).await);
        assert!(certificate_names(db)
            .await
            .contains(&"shop.example.test".to_string()));

        // The run's row, its certificate since replaced by an import: kept,
        // and undo says why.
        let imported = domain_row("api.example.test").insert(db).await.unwrap();
        let mut active: domains::ActiveModel = imported.clone().into();
        active.verification_method = Set("manual".to_string());
        active.update(db).await.unwrap();
        let kept = kept_reason(
            delete_run_certificate(&domains_service, "api.example.test", Some(imported.id)).await,
        );
        assert!(kept.contains("imported"), "{kept}");
        assert!(row_exists(db, imported.id).await);

        // A journal written before ids were kept cannot prove which row its
        // run made: undo keeps it and says so.
        let old = domain_row("old.example.test").insert(db).await.unwrap();
        let kept =
            kept_reason(delete_run_certificate(&domains_service, "Old.Example.TEST", None).await);
        assert!(kept.contains("cannot tell"), "{kept}");
        assert!(row_exists(db, old.id).await);
    }

    /// The neighbour of an undo without a recorded id: the run's row was
    /// deleted, and an operator re-created the name (now stored in
    /// lowercase). The old journal names the host exactly as the
    /// replacement is stored, yet undo keeps the replacement and its
    /// certificate.
    #[tokio::test]
    async fn undo_without_an_id_keeps_a_recreated_replacement() {
        let Some((test_db, domains_service)) =
            domains_test_service("reachability undo without an id").await
        else {
            return;
        };
        let db = test_db.db.as_ref();
        let original = domain_row("app.example.test").insert(db).await.unwrap();
        domains::Entity::delete_by_id(original.id)
            .exec(db)
            .await
            .unwrap();
        let replacement = domains_service
            .create_domain("App.Example.TEST", "http-01")
            .await
            .expect("the name is free again");
        assert_eq!(replacement.domain, "app.example.test");
        acme_certificate(&replacement).insert(db).await.unwrap();

        for spelling in ["App.Example.TEST", "app.example.test"] {
            let kept = kept_reason(delete_run_certificate(&domains_service, spelling, None).await);
            assert!(kept.contains("cannot tell"), "{kept}");
        }
        assert!(row_exists(db, replacement.id).await);
        assert_eq!(certificate_names(db).await, vec!["app.example.test"]);
    }

    /// An import committing while undo removes the run's row: undo either
    /// sees the imported certificate, or deletes nothing that changed since
    /// it read the row. Here the import holds the row when undo starts, and
    /// commits while undo waits for it; the imported certificate and key
    /// survive and undo says why it kept them.
    #[tokio::test]
    async fn undo_never_deletes_a_certificate_imported_while_it_runs() {
        use sea_orm::{
            ActiveModelTrait, ActiveValue::Set, ConnectionTrait, Statement, TransactionTrait,
        };

        let Some((test_db, domains_service)) =
            domains_test_service("reachability undo racing an import").await
        else {
            return;
        };
        let domains_service = Arc::new(domains_service);
        let db = test_db.db.clone();
        let created = domain_row("race.example.test")
            .insert(db.as_ref())
            .await
            .unwrap();

        // The import, holding the row's lock until it commits.
        let import = db.begin().await.unwrap();
        let mut active: domains::ActiveModel = created.clone().into();
        active.verification_method = Set("manual".to_string());
        active.status = Set("active".to_string());
        active.certificate = Set(Some("IMPORTED CERT".to_string()));
        active.private_key = Set(Some("IMPORTED KEY".to_string()));
        active.updated_at = Set(chrono::Utc::now());
        active.update(&import).await.unwrap();

        let undo = {
            let domains_service = domains_service.clone();
            let id = created.id;
            tokio::spawn(async move {
                delete_run_certificate(&domains_service, "race.example.test", Some(id)).await
            })
        };
        // Wait until undo is blocked on the row the import holds, so the
        // import commits between undo reading the row and deleting it.
        let mut blocked = false;
        for _ in 0..200 {
            let waiting = db
                .query_one(Statement::from_string(
                    db.get_database_backend(),
                    "SELECT count(*)::int4 AS n FROM pg_stat_activity \
                     WHERE datname = current_database() AND wait_event_type = 'Lock' \
                     AND query ILIKE '%domains%'",
                ))
                .await
                .unwrap()
                .and_then(|row| row.try_get::<i32>("", "n").ok())
                .unwrap_or(0);
            if waiting > 0 {
                blocked = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(blocked, "undo never waited for the importing transaction");
        import.commit().await.unwrap();

        let kept = kept_reason(undo.await.unwrap());
        assert!(kept.contains("imported"), "{kept}");
        let row = domains::Entity::find_by_id(created.id)
            .one(db.as_ref())
            .await
            .unwrap()
            .expect("the imported row survives");
        assert_eq!(row.verification_method, "manual");
        assert_eq!(row.certificate.as_deref(), Some("IMPORTED CERT"));
        assert_eq!(row.private_key.as_deref(), Some("IMPORTED KEY"));
    }

    /// #2407: the reachability setup does not order a certificate for an apex
    /// the wildcard named after it already lists, and still orders one when
    /// that wildcard does not list it.
    #[test]
    fn a_base_name_wildcard_covers_a_host_only_when_it_lists_it() {
        let certificate_for = |names: &[&str]| {
            let sans: Vec<String> = names.iter().map(|name| name.to_string()).collect();
            let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
            let csr =
                temps_core::node_pki::generate_node_keypair_csr(names[0], &sans).expect("csr");
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
                .expect("sign")
                .cert_pem
        };
        let now = chrono::Utc::now();
        let listing = certificate_for(&["*.example.com", "example.com"]);
        let omitting = certificate_for(&["*.example.com"]);

        assert!(active_rows_cover(
            "example.com",
            &[("*.example.com".to_string(), Some(listing), None)],
            Listener::ControlPlane,
            now
        ));
        assert!(!active_rows_cover(
            "example.com",
            &[("*.example.com".to_string(), Some(omitting), None)],
            Listener::ControlPlane,
            now
        ));
        assert!(!active_rows_cover(
            "example.com",
            &[],
            Listener::ControlPlane,
            now
        ));
        // The host's own row and the covering wildcard need no such check.
        assert!(active_rows_cover(
            "example.com",
            &[("example.com".to_string(), Some("CERT".to_string()), None)],
            Listener::ControlPlane,
            now
        ));
        assert!(active_rows_cover(
            "app.example.com",
            &[("*.example.com".to_string(), None, None)],
            Listener::ControlPlane,
            now
        ));

        // A worker is only sent the certificate named like the address, so a
        // wildcard, of either kind, never spares it an order.
        let listing = certificate_for(&["*.example.com", "example.com"]);
        assert!(!active_rows_cover(
            "example.com",
            &[("*.example.com".to_string(), Some(listing), None)],
            Listener::Worker,
            now
        ));
        assert!(!active_rows_cover(
            "app.example.com",
            &[("*.example.com".to_string(), None, None)],
            Listener::Worker,
            now
        ));
        assert!(active_rows_cover(
            "app.example.com",
            &[(
                "app.example.com".to_string(),
                Some("CERT".to_string()),
                None
            )],
            Listener::Worker,
            now
        ));

        // An expired certificate covers nothing, whatever its row: an
        // `active_renewal_failed` wildcard keeps that status after it expires.
        let expired = Some(now - chrono::Duration::hours(1));
        let current = Some(now + chrono::Duration::days(30));
        let listing = certificate_for(&["*.example.com", "example.com"]);
        for (domain, host) in [
            ("*.example.com", "example.com"),
            ("*.example.com", "app.example.com"),
            ("app.example.com", "app.example.com"),
        ] {
            let row = |expires| vec![(domain.to_string(), Some(listing.clone()), expires)];
            assert!(
                !active_rows_cover(host, &row(expired), Listener::ControlPlane, now),
                "{domain} for {host}"
            );
            assert!(
                active_rows_cover(host, &row(current), Listener::ControlPlane, now),
                "{domain} for {host}"
            );
        }
        assert!(!active_rows_cover(
            "app.example.com",
            &[(
                "app.example.com".to_string(),
                Some("CERT".to_string()),
                expired
            )],
            Listener::Worker,
            now
        ));

        // The host's own record that covers nothing is renewed, never
        // created again: expired, or in a state that is not active.
        let row = |domain: &str, expires, status: &str| {
            (
                domain.to_string(),
                Some("CERT".to_string()),
                expires,
                status.to_string(),
            )
        };
        for listener in [Listener::ControlPlane, Listener::Worker] {
            assert_eq!(
                certificate_state_of(
                    "app.example.com",
                    &[row("app.example.com", expired, "active_renewal_failed")],
                    listener,
                    now
                ),
                CertificateState::Recorded
            );
            assert_eq!(
                certificate_state_of(
                    "app.example.com",
                    &[row("app.example.com", None, "failed")],
                    listener,
                    now
                ),
                CertificateState::Recorded
            );
            assert_eq!(
                certificate_state_of(
                    "app.example.com",
                    &[row("app.example.com", current, "active")],
                    listener,
                    now
                ),
                CertificateState::Covered
            );
            assert_eq!(
                certificate_state_of("app.example.com", &[], listener, now),
                CertificateState::Missing
            );
        }
        // The listener serves the host's own certificate first, expired or
        // not: a valid wildcard beside it covers nothing, and the expired
        // one is renewed.
        let wildcard = {
            let sans = vec!["*.example.com".to_string(), "example.com".to_string()];
            let ca = temps_core::node_pki::generate_cluster_ca().expect("cluster CA");
            let csr =
                temps_core::node_pki::generate_node_keypair_csr(&sans[0], &sans).expect("csr");
            temps_core::node_pki::sign_node_csr(&ca.cert_pem, &ca.key_pem, &csr.csr_pem, &sans)
                .expect("sign")
                .cert_pem
        };
        for (host, wildcard_name) in [
            ("app.example.com", "*.example.com"),
            ("example.com", "*.example.com"),
        ] {
            let rows = [
                row(host, expired, "active_renewal_failed"),
                (
                    wildcard_name.to_string(),
                    Some(wildcard.clone()),
                    current,
                    "active".to_string(),
                ),
            ];
            assert_eq!(
                certificate_state_of(host, &rows, Listener::ControlPlane, now),
                CertificateState::Recorded,
                "{host}"
            );
            // Without a certificate of its own, the wildcard is what it is
            // served.
            let mut pending = rows.clone();
            pending[0].1 = None;
            pending[0].3 = "pending".to_string();
            assert_eq!(
                certificate_state_of(host, &pending, Listener::ControlPlane, now),
                CertificateState::Covered,
                "{host}"
            );
        }
        // A wildcard alone is no record of the host's.
        assert_eq!(
            certificate_state_of(
                "app.example.com",
                &[row("*.example.com", expired, "active_renewal_failed")],
                Listener::ControlPlane,
                now
            ),
            CertificateState::Missing
        );
    }

    /// A report built from an earlier consent describes that consent's
    /// listener (a consent moved from address A to B): planning must not use
    /// A, however late the report was written, so node 0 counts as not
    /// having applied the consent until it reports on B.
    #[test]
    fn node_0_reports_of_another_consent_are_not_planned_on() {
        let at = |t: &str| {
            chrono::DateTime::parse_from_rfc3339(t)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let consent_a = at("2026-11-24T09:00:00Z");
        let consent = temps_config::private_ingress::PrivateIngressConsent {
            listen: "10.8.0.2".into(),
            admit: vec![],
            tailscale_serve: false,
            updated_at: at("2026-11-24T10:00:00Z"),
        };
        let row = |https: &str, answers: Option<chrono::DateTime<chrono::Utc>>, written: &str| {
            let mut listening = serde_json::json!({
                "https": https,
                "admit": ["10.8.0.0/24"],
            });
            if let Some(answers) = answers {
                listening[temps_core::private_ingress::REPORT_CONSENT_AT_KEY] =
                    serde_json::json!(answers);
            }
            node_public_ingress::Model {
                node_id: 0,
                listen_address: None,
                http_port: 80,
                https_port: 443,
                public_address: None,
                interfaces: None,
                listening: Some(listening),
                mode: Some("private".into()),
                last_check: None,
                private_checks: None,
                tailscale: None,
                checked_at: None,
                created_at: at(written),
                updated_at: at(written),
            }
        };
        let not_applied = |fact: PrivateWorkerFact| {
            assert_eq!(fact.listener, None);
            assert_eq!(fact.ready(), None);
            assert!(fact
                .error
                .as_deref()
                .unwrap_or("")
                .contains("has not reported applying"));
        };
        // Written before B, about A.
        not_applied(
            control_plane_private_fact(
                Some(&consent),
                Some(&row(
                    "10.8.0.1:443",
                    Some(consent_a),
                    "2026-11-24T09:59:59Z",
                )),
            )
            .expect("consent exists"),
        );
        // Written after B by a pass that read A: still about A.
        not_applied(
            control_plane_private_fact(
                Some(&consent),
                Some(&row(
                    "10.8.0.1:443",
                    Some(consent_a),
                    "2026-11-24T10:00:01Z",
                )),
            )
            .expect("consent exists"),
        );
        // A report that answers no consent (an earlier version wrote it).
        not_applied(
            control_plane_private_fact(
                Some(&consent),
                Some(&row("10.8.0.1:443", None, "2026-11-24T10:00:01Z")),
            )
            .expect("consent exists"),
        );
        let fresh = control_plane_private_fact(
            Some(&consent),
            Some(&row(
                "10.8.0.2:443",
                Some(consent.updated_at),
                "2026-11-24T10:00:01Z",
            )),
        )
        .expect("consent exists");
        assert_eq!(fresh.ready(), Some("10.8.0.2".parse().unwrap()));
        assert_eq!(fresh.admit.as_deref(), Some("10.8.0.0/24"));
        assert!(control_plane_private_fact(
            None,
            Some(&row(
                "10.8.0.2:443",
                Some(consent.updated_at),
                "2026-11-24T10:00:01Z"
            ))
        )
        .is_none());
    }

    /// After consent is withdrawn or changed, serving stops at once while
    /// the old row 0, with its matching listener and passing inside check,
    /// is still in the table until the loop's next pass. The address status
    /// must not read it as bound.
    #[test]
    fn node_0_status_trusts_only_the_report_of_the_current_consent() {
        let at = |t: &str| {
            chrono::DateTime::parse_from_rfc3339(t)
                .unwrap()
                .with_timezone(&chrono::Utc)
        };
        let old_consent = at("2026-11-24T09:00:00Z");
        let new_consent = at("2026-11-24T10:00:00Z");
        let row = node_public_ingress::Model {
            node_id: temps_core::CONTROL_PLANE_NODE_ID,
            listen_address: None,
            http_port: 80,
            https_port: 443,
            public_address: None,
            interfaces: None,
            listening: Some(serde_json::json!({
                "https": "10.8.0.1:443",
                "admit": ["10.8.0.0/24"],
                (temps_core::private_ingress::REPORT_CONSENT_AT_KEY): old_consent,
            })),
            mode: Some("private".into()),
            last_check: None,
            private_checks: Some(serde_json::json!([{
                "address_id": "custom:1",
                "listener": "10.8.0.1",
                "outcome": "passed",
                "message": "",
                "received_at": old_consent,
            }])),
            tailscale: None,
            checked_at: None,
            created_at: old_consent,
            updated_at: old_consent,
        };
        let binding = PrivateBinding {
            address_id: "custom:1".into(),
            range: Some("10.8.0.0/24".into()),
            node_id: Some(temps_core::CONTROL_PLANE_NODE_ID),
            listener: Some("10.8.0.1".into()),
            via: None,
            service: None,
        };
        let facts = |row: Option<&node_public_ingress::Model>| {
            private_facts_of(
                &binding,
                temps_core::CONTROL_PLANE_NODE_ID,
                None,
                row,
                old_consent,
            )
        };
        // Under the consent it answers, the row says the address is bound.
        let current = current_control_plane_report(row.clone(), Some(old_consent));
        assert!(current.is_some());
        assert_eq!(facts(current.as_ref()).bound, Ok(()));
        // Withdrawn, or replaced by a newer consent: the row is not read.
        for consent_at in [None, Some(new_consent)] {
            let current = current_control_plane_report(row.clone(), consent_at);
            assert!(current.is_none(), "{consent_at:?}");
            let bound = facts(current.as_ref()).bound;
            assert!(
                bound
                    .as_ref()
                    .is_err_and(|e| e.contains("under its current consent")),
                "{bound:?}"
            );
        }
    }

    fn run_row(journal: Value, steps: Value) -> reachability_runs::Model {
        let now = Utc::now();
        reachability_runs::Model {
            id: 7,
            project_id: Some(1),
            environment_id: Some(1),
            kind: "apply".into(),
            audience: "public".into(),
            address: Some("app.example.com".into()),
            option: "tunnel".into(),
            plan_id: None,
            state: "interrupted".into(),
            steps,
            journal,
            context: serde_json::json!({}),
            undo: None,
            error: None,
            live_url: None,
            created_by: None,
            created_at: now,
            updated_at: now,
            finished_at: None,
        }
    }

    /// A journal or step list a newer Temps wrote is refused before
    /// anything is written back, never read as empty and saved.
    #[test]
    fn a_run_a_newer_temps_wrote_is_refused_not_emptied() {
        let unknown = serde_json::json!([{
            "key": "run7/future/app.example.com",
            "intent": { "type": "a_future_intent", "hostname": "app.example.com" },
            "state": "done"
        }]);
        assert!(stored_journal(&unknown).is_err());
        let row = run_row(unknown.clone(), serde_json::json!([]));
        // Shown, it reads as empty; changed, it is refused.
        assert!(record_of(&row).journal.is_empty());
        let error = record_to_change(&row).expect_err("refused");
        assert!(
            matches!(&error, ReachabilityError::Conflict(m) if m.contains("newer version of Temps")),
            "{error}"
        );
        let steps =
            serde_json::json!([{ "kind": "a_future_step", "label": "x", "status": "done" }]);
        assert!(record_to_change(&run_row(serde_json::json!([]), steps.clone())).is_err());
        // Recovery refuses either before it marks the run recovering: a
        // known journal does not carry an unknown step list through.
        assert!(journal_to_recover(&row).is_err());
        let known_journal = serde_json::json!([]);
        assert!(stored_journal(&known_journal).is_ok());
        let error = journal_to_recover(&run_row(known_journal, steps)).expect_err("refused");
        assert!(
            matches!(&error, ReachabilityError::Conflict(m) if m.contains("step list")),
            "{error}"
        );
        // What this Temps wrote reads back.
        let record = record_to_change(&run_row(serde_json::json!([]), serde_json::json!([])))
            .expect("readable");
        assert!(record.journal.is_empty() && record.steps.is_empty());
        assert!(
            journal_to_recover(&run_row(serde_json::json!([]), serde_json::json!([])))
                .is_ok_and(|journal| journal.is_empty())
        );
    }

    #[test]
    fn a_wildcard_is_never_made_signed_in() {
        let signed_in = AddressAudience::signed_in(GateKind::Temps, None);
        let error = refuse_signed_in_wildcard("*.example.com", &signed_in)
            .expect_err("a wildcard has no single callback host");
        assert!(error.contains("*.example.com is a wildcard"), "{error}");
        assert!(refuse_signed_in_wildcard("app.example.com", &signed_in).is_ok());
        // Public and private wildcards are unchanged.
        assert!(refuse_signed_in_wildcard("*.example.com", &AddressAudience::public()).is_ok());
    }

    /// An environment domain stored as the bare label under the preview
    /// domain is the same address `gather` expands it to, so lookups by
    /// address have to try the label too.
    #[test]
    fn preview_labels_round_trip_with_their_expansion() {
        let preview = "apps.example.test";
        let host = expand_environment_domain("shop", preview);
        assert_eq!(preview_label(&host, preview).as_deref(), Some("shop"));
        assert_eq!(
            names_with_preview_labels(&[host.clone(), "other.example.com".into()], preview),
            vec![host, "other.example.com".to_string(), "shop".to_string()]
        );
        // Deeper names, other domains and an unset preview domain have no
        // label form.
        assert_eq!(preview_label("a.shop.apps.example.test", preview), None);
        assert_eq!(preview_label("shop.example.com", preview), None);
        assert_eq!(preview_label("shop.apps.example.test", ""), None);
        assert_eq!(
            expand_environment_domain("Shop.Example.COM.", preview),
            "shop.example.com"
        );
    }

    /// ADR 065 D9: a Cloudflare Access address stays on its tunnel even
    /// when its environment domain row holds only the label.
    #[tokio::test]
    async fn an_access_address_stored_as_a_label_is_not_moved_off_its_tunnel() {
        use sea_orm::{ActiveModelTrait, Set};

        let Ok(test_db) = temps_test_utils::TestDatabase::with_migrations().await else {
            eprintln!("Docker/Postgres unavailable; skipping");
            return;
        };
        let db = test_db.connection_arc();
        let preview = "apps.example.test";
        let server = temps_config::ServerConfig::new(
            "127.0.0.1:0".to_string(),
            test_db.database_url.clone(),
            None,
            None,
        )
        .expect("server config");
        let config = Arc::new(ConfigService::new(Arc::new(server), db.clone()));
        let mut settings = config.get_settings().await.expect("settings");
        settings.preview_domain = preview.to_string();
        config
            .update_settings(settings)
            .await
            .expect("save settings");

        let now = Utc::now();
        let project = projects::ActiveModel {
            name: Set("Access label".into()),
            repo_name: Set("access-label".into()),
            repo_owner: Set("owner".into()),
            slug: Set("access-label".into()),
            preset: Set(temps_entities::preset::Preset::NextJs),
            directory: Set("/".into()),
            main_branch: Set("main".into()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("project");
        let environment = environments::ActiveModel {
            project_id: Set(project.id),
            name: Set("production".into()),
            slug: Set("production".into()),
            subdomain: Set("access-label-production".into()),
            host: Set(String::new()),
            upstreams: Set(Default::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");
        environment_domains::ActiveModel {
            environment_id: Set(environment.id),
            domain: Set("shop".into()),
            audience: Set(temps_entities::audience::SIGNED_IN.into()),
            gate: Set(Some(
                temps_entities::audience::GATE_CLOUDFLARE_ACCESS.into(),
            )),
            created_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("label-form environment domain");

        let encryption = Arc::new(
            temps_core::EncryptionService::new("0123456789abcdef0123456789abcdef").expect("key"),
        );
        let providers = Arc::new(temps_dns::DnsProviderService::new(
            db.clone(),
            encryption.clone(),
        ));
        let records = Arc::new(temps_dns::ManagedDnsRecordService::new(
            db.clone(),
            providers.clone(),
            encryption.clone(),
        ));
        let ways_in = WaysIn {
            db: db.clone(),
            connectors: Arc::new(IngressConnectorService::new(
                db.clone(),
                encryption,
                providers,
                records,
                Arc::new(temps_routes::CachedPeerTable::new(db.clone())),
            )),
            config,
        };

        let host = expand_environment_domain("shop", preview);
        assert_eq!(
            ways_in.check_move_off(&host).await,
            Err(ACCESS_TUNNEL_ONLY.to_string())
        );
        assert_eq!(
            ways_in.check_move_off("unrelated.example.com").await,
            Ok(())
        );
    }

    #[tokio::test]
    async fn a_cancelled_undo_frees_its_environment() {
        let active = Arc::new(Mutex::new(HashSet::from([7, 8])));
        let undo = {
            let claim = EnvironmentClaim {
                active: Arc::clone(&active),
                probes: Arc::new(Probes::default()),
                environment_id: 7,
            };
            async move {
                // The request goes away while the undo waits here.
                std::future::pending::<()>().await;
                drop(claim);
            }
        };
        let cancelled = tokio::time::timeout(Duration::from_millis(10), undo).await;
        assert!(cancelled.is_err(), "the undo should still be waiting");

        let active = active.lock().expect("active environments");
        assert!(
            !active.contains(&7),
            "a cancelled undo kept its environment busy"
        );
        assert!(
            active.contains(&8),
            "another environment's run was freed too"
        );
    }

    /// A run holds its environment from the claim, through the writes that
    /// record it, to the end of the task that carries it out.
    #[tokio::test]
    async fn a_run_frees_its_environment_however_it_ends() {
        let active = Arc::new(Mutex::new(HashSet::new()));
        let probes = Arc::new(Probes::default());
        let take = || EnvironmentClaim::take(&active, &probes, 7).expect("lock");

        // Cancelled with its request while it is being recorded.
        let claim = take().expect("free");
        assert!(take().is_none(), "one run at a time");
        let start = async move {
            std::future::pending::<()>().await;
            drop(claim);
        };
        assert!(tokio::time::timeout(Duration::from_millis(10), start)
            .await
            .is_err());

        // A write fails before the run starts.
        let start = {
            let claim = take().expect("a cancelled start kept its environment busy");
            async move {
                let _claim = claim;
                Err::<(), _>("the database went away")
            }
        };
        assert!(start.await.is_err());

        // The task carrying it out panics.
        let claim = take().expect("a failed start kept its environment busy");
        let run = tokio::spawn(async move {
            let _claim = claim;
            panic!("a step panicked");
        });
        assert!(run.await.is_err());
        assert!(take().is_some(), "a panicked run kept its environment busy");
    }

    /// A run cancelled after its row was written leaves the row `running`
    /// with nothing carrying it: the next one waits for the reconciler.
    #[tokio::test]
    async fn an_environment_with_an_unfinished_run_nothing_carries_is_not_claimed() {
        let active = Arc::new(Mutex::new(HashSet::new()));
        let probes = Arc::new(Probes::default());
        for state in UNFINISHED {
            assert!(RunState::parse(state).is_active(), "{state}");
            let mut orphan = run_row(serde_json::json!([]), serde_json::json!([]));
            orphan.state = state.to_string();
            let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([vec![orphan]])
                .into_connection();
            let refused = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
                .await
                .err();
            assert!(
                matches!(
                    &refused,
                    Some(ReachabilityError::Conflict(why)) if why.starts_with(RECOVERING)
                ),
                "{state}: {refused:?}"
            );
            // Not kept: the reconciler skips an environment something holds.
            assert!(active.lock().expect("lock").is_empty(), "{state}");
        }

        // Once it is settled the environment is free, and held while one runs.
        let db = sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
            .append_query_results([Vec::<reachability_runs::Model>::new()])
            .into_connection();
        let claim = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
            .await
            .expect("free");
        let refused = EnvironmentClaim::for_run(&db, &active, &probes, 1, "busy")
            .await
            .err();
        assert!(
            matches!(&refused, Some(ReachabilityError::Conflict(why)) if why == "busy"),
            "{refused:?}"
        );
        drop(claim);
        let log = format!("{:?}", db.into_transaction_log());
        for state in UNFINISHED {
            assert!(log.contains(state), "{log}");
        }
    }
}
