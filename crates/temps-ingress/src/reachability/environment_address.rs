// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The primary address of an environment, the preview domain's status and
//! the deploy warning, for the surfaces outside this crate (ADR 068 D2, D4,
//! D5). The facts come from [`ReachabilityService`]; the decisions from
//! [`addresses`](super::addresses).
//!
//! Both answers are cached: an environment's address for
//! [`ADDRESS_TTL`] (the monitor and the project page ask often, and judging
//! an address can take a DNS lookup), the preview domain's status for
//! [`PREVIEW_TTL`] or until what it depends on changes.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QuerySelect};
use serde::Serialize;
use temps_core::environment_address::{
    EnvironmentAddress, EnvironmentAddressError, EnvironmentAddresses, PreviewDomainStatus,
    ReachabilityWarning,
};
use temps_core::notifications::{
    NotificationData, NotificationPriority, NotificationService, NotificationSource,
    NotificationType,
};
use temps_entities::{
    deployment_containers, deployments, ingress_connector_nodes, ingress_connectors,
    node_public_ingress,
};
use tracing::{debug, info, warn};
use utoipa::ToSchema;

use super::addresses::{
    no_address_reason, preview_domain_status, primary_address, reachability_warning,
    PreviewDomainFacts, TunnelOffer, WarningFacts,
};
use super::compute::{is_local_only, Resolution};
use super::model::Audience;
use super::service::{resolve, ReachabilityError, ReachabilityService};
use super::transitions::{summarize, ReachabilityTransitions, TransitionScope};

/// How long an environment's address is reused.
pub const ADDRESS_TTL: Duration = Duration::from_secs(60);
/// How long the last address computed for an environment answers a list
/// (`cached`), which never computes one. Monitors judge an environment about
/// once a minute; past this a list says nothing rather than something old.
pub const LISTED_TTL: Duration = Duration::from_secs(15 * 60);
/// How long the preview domain's status is reused when nothing it depends
/// on changed (D2: "every 30 minutes").
pub const PREVIEW_TTL: Duration = Duration::from_secs(30 * 60);
/// Most environments whose address is kept: beyond it the oldest go.
const MAX_CACHED: usize = 1024;
/// A connector that carries traffic.
const CONNECTOR_READY: &str = "ready";

/// `GET /settings/preview-domain/status` (ADR 068 D2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PreviewDomainStatusResponse {
    #[schema(example = "apps.example.com")]
    pub preview_domain: String,
    pub status: PreviewDomainStatus,
    /// Why, in words.
    pub reason: String,
    /// The tunnel that gives every environment an address instead, when
    /// one does (ADR 068 D3): apps are reachable without this domain.
    pub tunnel_environment_hosts: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub checked_at: DateTime<Utc>,
}

struct PreviewCache {
    key: String,
    at: Instant,
    response: PreviewDomainStatusResponse,
}

/// The batch key of an environment's warning notification (D5.4).
pub fn episode_key(environment_id: i32) -> String {
    format!("reachability:{environment_id}")
}

/// An environment's address as it was last judged.
struct CachedAddress {
    /// When it was stored: what its freshness is counted from.
    at: Instant,
    /// When the addresses it was judged from were read. A judgment made
    /// from an older reading never replaces it.
    gathered_at: Instant,
    /// The preview domain it was judged under. Another one renames every
    /// environment, and the old name stops opening at once.
    preview_domain: String,
    address: EnvironmentAddress,
}

/// The addresses last judged, by environment.
#[derive(Default)]
struct AddressCache(Mutex<HashMap<i32, CachedAddress>>);

impl AddressCache {
    /// Keep the address for the lists and the next minute. Two judgments
    /// of an environment can overlap (a deployment going live during a
    /// monitor check) and the older one can finish last: what it says is
    /// returned to its caller, and never replaces the newer answer here.
    fn remember(&self, address: &EnvironmentAddress, preview_domain: &str, gathered_at: Instant) {
        let Ok(mut cache) = self.0.lock() else {
            return;
        };
        cache.retain(|_, cached| cached.at.elapsed() < LISTED_TTL);
        if cache
            .get(&address.environment_id)
            .is_some_and(|cached| cached.gathered_at > gathered_at)
        {
            debug!(
                environment_id = address.environment_id,
                "an address judged from an older reading than the one kept is not kept"
            );
            return;
        }
        if cache.len() >= MAX_CACHED {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, cached)| cached.at)
                .map(|(id, _)| *id)
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            address.environment_id,
            CachedAddress {
                at: Instant::now(),
                gathered_at,
                preview_domain: preview_domain.to_string(),
                address: address.clone(),
            },
        );
    }

    /// The address when it was judged within `ttl` and, when the preview
    /// domain is known, under that one.
    fn within(
        &self,
        environment_id: i32,
        ttl: Duration,
        preview_domain: Option<&str>,
    ) -> Option<EnvironmentAddress> {
        let cache = self.0.lock().ok()?;
        cache
            .get(&environment_id)
            .filter(|cached| {
                cached.at.elapsed() < ttl
                    && preview_domain.is_none_or(|domain| domain == cached.preview_domain)
            })
            .map(|cached| cached.address.clone())
    }
}

/// A turn per environment. [`MAX_CACHED`] of them at most; the ones nobody
/// holds or waits for are dropped beyond that.
#[derive(Default)]
struct Turns(Mutex<HashMap<i32, Arc<tokio::sync::Mutex<()>>>>);

impl Turns {
    fn of(&self, environment_id: i32) -> Arc<tokio::sync::Mutex<()>> {
        let Ok(mut turns) = self.0.lock() else {
            return Arc::default();
        };
        if turns.len() >= MAX_CACHED && !turns.contains_key(&environment_id) {
            turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        }
        turns.entry(environment_id).or_default().clone()
    }
}

pub struct EnvironmentAddressService {
    reachability: Arc<ReachabilityService>,
    notifications: Arc<dyn NotificationService>,
    /// Records when an address stops or starts being reachable, and raises
    /// the alarm for a route that broke.
    transitions: Arc<ReachabilityTransitions>,
    cache: AddressCache,
    /// One judgment of an environment at a time, from reading its addresses
    /// to keeping the answer. Two that overlap each hold evidence from a
    /// different moment (the list of addresses, a DNS answer, a
    /// certificate), and the one that began later is not always the one
    /// that looked last: taken in turn, the later one always is.
    turns: Turns,
    preview: tokio::sync::Mutex<Option<PreviewCache>>,
}

impl EnvironmentAddressService {
    pub fn new(
        reachability: Arc<ReachabilityService>,
        notifications: Arc<dyn NotificationService>,
        transitions: Arc<ReachabilityTransitions>,
    ) -> Self {
        Self {
            reachability,
            notifications,
            transitions,
            cache: AddressCache::default(),
            turns: Turns::default(),
            preview: tokio::sync::Mutex::new(None),
        }
    }

    /// D2, recomputed when the preview domain, the tunnels or the nodes'
    /// public ingress changed, and at least every [`PREVIEW_TTL`].
    pub async fn preview_domain_status(
        &self,
    ) -> Result<PreviewDomainStatusResponse, ReachabilityError> {
        let settings = self.reachability.settings().await?;
        let db = self.reachability.deps.db.as_ref();
        let connectors = ingress_connectors::Entity::find().all(db).await?;
        let ingress = node_public_ingress::Entity::find()
            .select_only()
            .column(node_public_ingress::Column::NodeId)
            .column(node_public_ingress::Column::UpdatedAt)
            .into_tuple::<(i32, DateTime<Utc>)>()
            .all(db)
            .await?;
        let key = format!(
            "{}|{:?}|{:?}|{}|{}",
            settings.preview_domain,
            settings.edge_target,
            settings.external_url,
            connectors
                .iter()
                .map(|c| format!("{}:{}:{}:{}", c.id, c.domain, c.status, c.updated_at))
                .collect::<Vec<_>>()
                .join(","),
            ingress
                .iter()
                .map(|(id, at)| format!("{id}:{at}"))
                .collect::<Vec<_>>()
                .join(","),
        );
        let mut cached = self.preview.lock().await;
        if let Some(entry) = cached.as_ref() {
            if entry.key == key && entry.at.elapsed() < PREVIEW_TTL {
                return Ok(entry.response.clone());
            }
        }
        let domain = settings
            .preview_domain
            .trim()
            .trim_start_matches("*.")
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let probe = if domain.is_empty() || is_local_only(&domain) {
            Resolution::Skipped
        } else {
            let label = format!(
                "temps-probe-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            );
            match resolve(&format!("{label}.{domain}")).await {
                Ok(ips) if ips.is_empty() => Resolution::NoRecord,
                Ok(ips) => Resolution::Ips(ips),
                Err(error) => Resolution::Failed(error),
            }
        };
        let zones: Vec<String> = connectors
            .iter()
            .filter(|c| c.status == CONNECTOR_READY)
            .map(|c| c.domain.clone())
            .collect();
        let directs = self.reachability.directs(&settings).await;
        let (status, reason) = preview_domain_status(
            &PreviewDomainFacts {
                preview_domain: &domain,
                probe,
                tunnel_zones: &zones,
            },
            &directs,
        );
        let response = PreviewDomainStatusResponse {
            preview_domain: settings.preview_domain.clone(),
            status,
            reason,
            tunnel_environment_hosts: connectors
                .iter()
                .find(|c| c.environment_hosts && !crate::service::is_deleting(c))
                .map(|c| c.name.clone()),
            checked_at: Utc::now(),
        };
        info!(
            preview_domain = %response.preview_domain,
            status = status.as_str(),
            "classified the preview domain"
        );
        *cached = Some(PreviewCache {
            key,
            at: Instant::now(),
            response: response.clone(),
        });
        Ok(response)
    }

    /// The environment's address, judged now, once the judgment of it that
    /// is under way (if any) has ended.
    pub async fn compute(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<EnvironmentAddress, ReachabilityError> {
        let _turn = self.turns.of(environment_id).lock_owned().await;
        self.judge_in_turn(project_id, environment_id).await
    }

    /// [`Self::compute`], for a caller that holds the environment's turn.
    async fn judge_in_turn(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<EnvironmentAddress, ReachabilityError> {
        let reach = &self.reachability;
        // Before anything is read: it orders this judgment among the
        // others of the environment.
        let gathered_at = Instant::now();
        let scope = reach.scope(project_id, environment_id).await?;
        let settings = reach.settings().await?;
        let gathered = reach
            .gather(&scope.project, &scope.environment, &settings.preview_domain)
            .await?;
        let directs = reach.directs(&settings).await;
        let mut addresses = reach
            .judge(
                environment_id,
                &gathered.addresses,
                &directs,
                gathered.deployed,
                &scope.environment.name,
                // The address is cached a minute above this, and after a
                // deployment it must say what answers now.
                super::probe_cache::ProbeMode::Fresh,
            )
            .await;
        let taken = self
            .transitions
            .observe(
                &TransitionScope {
                    project_id,
                    project_slug: scope.project.slug.clone(),
                    environment_id,
                    environment_name: scope.environment.name.clone(),
                    deployment_id: scope.environment.current_deployment_id,
                    deployed: gathered.deployed,
                    gathered_at,
                },
                &addresses,
            )
            .await;
        // After the judgment is recorded, so a break it just confirmed counts.
        super::transitions::mark_lost_internet(
            reach.deps.db.as_ref(),
            environment_id,
            &mut addresses,
        )
        .await;
        let summary = summarize(&addresses);
        let primary = primary_address(&addresses);
        let no_address = if primary.is_none() {
            no_address_reason(&addresses)
        } else {
            None
        };

        let warning = if no_address.is_some() && gathered.deployed {
            let preview = self.preview_domain_status().await?.status;
            let db = reach.deps.db.as_ref();
            // A tunnel carries what every one of its replicas serves
            // (ADR-107 D4): any tunnel for an environment on workers, only
            // one running on the control plane alone for one that is not.
            let ready = ingress_connectors::Entity::find()
                .filter(ingress_connectors::Column::Status.eq(CONNECTOR_READY))
                .all(db)
                .await?;
            let connectors = if gathered.on_workers || ready.is_empty() {
                ready
            } else {
                let placements = ingress_connector_nodes::Entity::find()
                    .filter(
                        ingress_connector_nodes::Column::ConnectorId
                            .is_in(ready.iter().map(|c| c.id)),
                    )
                    .all(db)
                    .await?;
                let carriers = control_plane_only(&placements);
                ready
                    .into_iter()
                    .filter(|c| carriers.contains(&c.id))
                    .collect()
            };
            // The host a tunnel's environment hosts would give it (D3). A
            // tunnel that already has them on is preferred, and an environment
            // with a private or
            // signed-in address is never offered a public tunnel host.
            let restricted = addresses.iter().any(|a| a.audience != Audience::Public);
            let label = super::environment_hosts::environment_host_label(
                &scope.project.slug,
                &scope.environment,
                settings.production_hostname_template.as_deref(),
            );
            let mut connectors = if restricted { Vec::new() } else { connectors };
            // Keep the configured environment-host tunnel first, but offer the
            // other zones too: adding one domain does not change that opt-in.
            connectors.sort_by_key(|c| (!c.environment_hosts, c.id));
            let tunnels: Vec<TunnelOffer> = connectors
                .into_iter()
                .map(|c| TunnelOffer {
                    connector_id: c.id,
                    hostname: super::environment_hosts::natural_host(
                        &super::environment_hosts::tunnel_label(&label, c.host_suffix.as_deref()),
                        &c.domain,
                    ),
                    name: c.name,
                })
                .collect();
            let portless = match scope.environment.current_deployment_id {
                Some(id) => self.is_portless(id).await?,
                None => false,
            };
            reachability_warning(&WarningFacts {
                environment_id,
                label: &scope.environment.subdomain,
                project_slug: &scope.project.slug,
                deployed: gathered.deployed,
                hosted_externally: scope.project.hosting
                    == temps_entities::types::Hosting::External,
                portless,
                addresses: &addresses,
                preview,
                tunnels: &tunnels,
                public_ingress: !directs.is_empty(),
            })
        } else {
            None
        };

        let address = EnvironmentAddress {
            environment_id,
            primary,
            no_address_reason: no_address,
            warning,
            reach: summary,
        };
        // A judgment the recorder dropped as older than the last one taken
        // is returned to its caller and kept nowhere.
        if taken {
            self.cache
                .remember(&address, &settings.preview_domain, gathered_at);
        }
        Ok(address)
    }

    /// A deployment with containers none of which declares a port, and no
    /// static files: a background worker nobody opens. Containers that are
    /// gone count too: a deployment that stops the running version first, as
    /// Compose does, leaves the environment's current one with none for a few
    /// seconds, and it did not become a website in them.
    async fn is_portless(&self, deployment_id: i32) -> Result<bool, ReachabilityError> {
        is_portless(self.reachability.deps.db.as_ref(), deployment_id).await
    }

    /// Open or close the environment's notification episode (D5.4).
    async fn notify(&self, project_id: i32, address: &EnvironmentAddress) {
        let key = episode_key(address.environment_id);
        let result = match &address.warning {
            Some(warning) => self
                .notifications
                .open_episode(&key, notification(project_id, warning))
                .await
                .map(|sent| {
                    if sent {
                        info!(
                            environment_id = address.environment_id,
                            "sent the reachability warning notification"
                        );
                    }
                }),
            // Only a reachable address clears it: "being set up" or "cannot
            // tell" leaves the episode as it is, so a flaky lookup never
            // sends it again.
            None if address.primary.is_some() => self.notifications.close_episode(&key).await,
            None => Ok(()),
        };
        if let Err(error) = result {
            warn!(
                environment_id = address.environment_id,
                %error,
                "could not update the reachability warning notification"
            );
        }
    }
}

async fn is_portless(
    db: &sea_orm::DatabaseConnection,
    deployment_id: i32,
) -> Result<bool, ReachabilityError> {
    let static_dir = deployments::Entity::find_by_id(deployment_id)
        .one(db)
        .await?
        .and_then(|d| d.static_dir_location);
    if static_dir.is_some() {
        return Ok(false);
    }
    let ports: Vec<Option<i32>> = deployment_containers::Entity::find()
        .filter(deployment_containers::Column::DeploymentId.eq(deployment_id))
        .select_only()
        .column(deployment_containers::Column::ContainerPort)
        .into_tuple::<Option<i32>>()
        .all(db)
        .await?;
    Ok(!ports.is_empty() && ports.iter().all(Option::is_none))
}

fn notification(project_id: i32, warning: &ReachabilityWarning) -> NotificationData {
    let mut metadata = HashMap::new();
    metadata.insert("project_id".to_string(), project_id.to_string());
    metadata.insert(
        "environment_id".to_string(),
        warning.environment_id.to_string(),
    );
    metadata.insert("kind".to_string(), "reachability_warning".to_string());
    NotificationData {
        title: format!("Make {} reachable", warning.environment),
        message: warning.message(),
        notification_type: NotificationType::Info,
        priority: NotificationPriority::Normal,
        severity: Some("info".to_string()),
        metadata,
        project_id: Some(project_id),
        environment_id: Some(warning.environment_id),
        source: Some(NotificationSource::Platform),
        ..Default::default()
    }
}

fn address_error(
    project_id: i32,
    environment_id: i32,
    error: ReachabilityError,
) -> EnvironmentAddressError {
    EnvironmentAddressError {
        project_id,
        environment_id,
        reason: error.to_string(),
    }
}

#[async_trait]
impl EnvironmentAddresses for EnvironmentAddressService {
    async fn address(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Result<EnvironmentAddress, EnvironmentAddressError> {
        // Settings that cannot be read now do not make the address wrong.
        let settings = self.reachability.deps.config.settings().await.ok();
        let preview_domain = settings.as_ref().map(|s| s.preview_domain.as_str());
        if let Some(address) = self
            .cache
            .within(environment_id, ADDRESS_TTL, preview_domain)
        {
            return Ok(address);
        }
        let _turn = self.turns.of(environment_id).lock_owned().await;
        // Judged by another caller while this one waited for the turn.
        if let Some(address) = self
            .cache
            .within(environment_id, ADDRESS_TTL, preview_domain)
        {
            return Ok(address);
        }
        self.judge_in_turn(project_id, environment_id)
            .await
            .map_err(|e| address_error(project_id, environment_id, e))
    }

    fn cached(&self, environment_id: i32) -> Option<EnvironmentAddress> {
        let settings = self.reachability.deps.config.last_read_settings();
        self.cache.within(
            environment_id,
            LISTED_TTL,
            settings.as_ref().map(|s| s.preview_domain.as_str()),
        )
    }

    async fn deployment_completed(
        &self,
        project_id: i32,
        environment_id: i32,
    ) -> Option<ReachabilityWarning> {
        match self.compute(project_id, environment_id).await {
            Ok(address) => {
                self.notify(project_id, &address).await;
                address.warning
            }
            Err(error) => {
                warn!(
                    project_id,
                    environment_id,
                    %error,
                    "could not tell whether the deployed environment is reachable"
                );
                None
            }
        }
    }
}

/// Connectors that run on the control plane and on no worker: the only
/// ones that carry an environment the control plane serves alone
/// (ADR-107 D4).
fn control_plane_only(
    placements: &[ingress_connector_nodes::Model],
) -> std::collections::HashSet<i32> {
    let mut on_workers = std::collections::HashSet::new();
    let mut on_control_plane = std::collections::HashSet::new();
    for row in placements {
        if row.node_id == temps_core::CONTROL_PLANE_NODE_ID {
            on_control_plane.insert(row.connector_id);
        } else {
            on_workers.insert(row.connector_id);
        }
    }
    on_control_plane
        .into_iter()
        .filter(|id| !on_workers.contains(id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use temps_core::environment_address::{ReachabilityFix, ReachabilityFixKind};

    fn placement(connector_id: i32, node_id: i32) -> ingress_connector_nodes::Model {
        ingress_connector_nodes::Model {
            id: connector_id * 100 + node_id,
            connector_id,
            node_id,
            driver: None,
            state: "ready".into(),
            ready_connections: None,
            connector_ref: None,
            last_error: None,
            reported_at: None,
            created_at: Utc::now(),
        }
    }

    /// ADR-107 D4: an environment the control plane serves alone is offered
    /// only a tunnel no worker runs a replica of.
    #[test]
    fn only_tunnels_on_the_control_plane_alone_carry_a_control_plane_environment() {
        let carriers = control_plane_only(&[
            placement(1, temps_core::CONTROL_PLANE_NODE_ID),
            placement(2, temps_core::CONTROL_PLANE_NODE_ID),
            placement(2, 7),
            placement(3, 7),
        ]);
        assert_eq!(carriers, std::collections::HashSet::from([1]));
    }

    #[test]
    fn an_address_judged_from_an_older_reading_does_not_replace_a_newer_one() {
        let address = |reason: Option<&str>| EnvironmentAddress {
            environment_id: 9,
            primary: None,
            no_address_reason: reason.map(str::to_string),
            warning: None,
            reach: None,
        };
        const DOMAIN: &str = "localho.st";
        let cache = AddressCache::default();
        let older = Instant::now();
        let newer = older + Duration::from_millis(5);
        // The check that read the addresses last finishes first.
        cache.remember(&address(None), DOMAIN, newer);
        // The one that read them earlier finishes afterwards: not kept.
        cache.remember(&address(Some("No DNS record exists yet.")), DOMAIN, older);
        let kept = cache.within(9, ADDRESS_TTL, None).expect("an address");
        assert_eq!(kept.no_address_reason, None);
        // The next judgment replaces it, and so does one from the same
        // reading.
        cache.remember(&address(Some("The tunnel is down.")), DOMAIN, newer);
        let kept = cache
            .within(9, LISTED_TTL, Some(DOMAIN))
            .expect("an address");
        assert_eq!(
            kept.no_address_reason.as_deref(),
            Some("The tunnel is down.")
        );
        assert!(
            cache.within(9, Duration::ZERO, None).is_none(),
            "its age counts"
        );
        assert!(cache.within(10, ADDRESS_TTL, None).is_none());
        // Every environment is named for the preview domain: under another
        // one, what was judged is about a name that no longer opens.
        assert!(cache
            .within(9, LISTED_TTL, Some("192-168-1-20.sslip.io"))
            .is_none());
    }

    struct NoAlarms;

    #[async_trait]
    impl super::super::transitions::RouteAlarms for NoAlarms {
        async fn open(
            &self,
            _: &super::super::transitions::TransitionScope,
            _: &str,
            _: &str,
            _: bool,
        ) -> Result<bool, super::super::transitions::TransitionError> {
            Ok(true)
        }
        async fn close(
            &self,
            _: i32,
            _: i32,
        ) -> Result<(), super::super::transitions::TransitionError> {
            Ok(())
        }
        async fn close_if_deleted(
            &self,
            _: i32,
            _: i32,
        ) -> Result<(), super::super::transitions::TransitionError> {
            Ok(())
        }
        async fn close_of_deleted_environments(
            &self,
        ) -> Result<usize, super::super::transitions::TransitionError> {
            Ok(0)
        }
    }

    struct NoMail;

    #[async_trait]
    impl NotificationService for NoMail {
        async fn send_email(
            &self,
            _: temps_core::notifications::EmailMessage,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn send_notification(
            &self,
            _: NotificationData,
        ) -> Result<(), temps_core::notifications::NotificationError> {
            Ok(())
        }
        async fn is_configured(
            &self,
        ) -> Result<bool, temps_core::notifications::NotificationError> {
            Ok(false)
        }
    }

    /// A new preview domain renames every environment: what was judged about
    /// the old name is not given out for the new one, however young it is.
    #[tokio::test]
    async fn an_address_judged_under_another_preview_domain_is_not_given_out() {
        use super::super::service::tests::{reachability_service, seed_environment};
        let Some((test_db, reachability)) =
            reachability_service("an_address_judged_under_another_preview_domain").await
        else {
            return;
        };
        let (project_id, environment_id) = seed_environment(test_db.db.as_ref(), "renamed").await;
        let config = reachability.deps.config.clone();
        let rename = |domain: &'static str| {
            let config = config.clone();
            async move {
                let mut settings = (*config.settings().await.expect("settings")).clone();
                settings.preview_domain = domain.into();
                config.update_settings(settings).await.expect("saved");
                config.settings().await.expect("read again");
            }
        };
        let service = EnvironmentAddressService::new(
            Arc::new(reachability),
            Arc::new(NoMail),
            Arc::new(ReachabilityTransitions::new(
                test_db.connection_arc(),
                Arc::new(NoAlarms),
            )),
        );
        const JUDGED: &str = "Judged under the first name.";
        let judged = EnvironmentAddress {
            environment_id,
            primary: None,
            no_address_reason: Some(JUDGED.into()),
            warning: None,
            reach: None,
        };

        rename("first.invalid").await;
        service
            .cache
            .remember(&judged, "first.invalid", Instant::now());
        let kept = service.address(project_id, environment_id).await;
        assert_eq!(
            kept.expect("an address").no_address_reason.as_deref(),
            Some(JUDGED)
        );
        assert!(service.cached(environment_id).is_some());

        rename("second.invalid").await;
        assert!(service.cached(environment_id).is_none());
        let renamed = service.address(project_id, environment_id).await;
        assert_ne!(
            renamed.expect("an address").no_address_reason.as_deref(),
            Some(JUDGED)
        );
        // Judged again, and kept under the name it now has.
        let kept = service
            .cache
            .within(environment_id, ADDRESS_TTL, Some("second.invalid"));
        assert!(kept.is_some());
    }

    #[tokio::test]
    async fn judgments_of_one_environment_take_turns_and_others_do_not_wait() {
        let turns = Turns::default();
        let held = turns.of(7).lock_owned().await;
        // The same environment waits; another one does not.
        assert!(turns.of(7).try_lock().is_err());
        assert!(turns.of(8).try_lock().is_ok());
        drop(held);
        assert!(turns.of(7).try_lock().is_ok());
    }

    #[tokio::test]
    async fn turns_nobody_holds_are_dropped_when_there_are_too_many() {
        let turns = Turns::default();
        let held = turns.of(1).lock_owned().await;
        for environment_id in 2..=MAX_CACHED as i32 {
            turns.of(environment_id);
        }
        assert_eq!(turns.0.lock().expect("turns").len(), MAX_CACHED);
        turns.of(MAX_CACHED as i32 + 1);
        let kept = turns.0.lock().expect("turns").len();
        assert_eq!(kept, 2, "the one that is held, and the new one");
        // The held one is still the same lock.
        assert!(turns.of(1).try_lock().is_err());
        drop(held);
    }

    #[test]
    fn the_episode_key_is_per_environment() {
        assert_eq!(episode_key(42), "reachability:42");
    }

    #[test]
    fn the_notification_carries_the_warning_words() {
        let warning = ReachabilityWarning {
            environment_id: 9,
            environment: "shop-production".into(),
            headline: "Deployed, but nobody can reach shop-production yet".into(),
            reason: "shop-production.localho.st only resolves to this computer.".into(),
            fixes: vec![ReachabilityFix {
                kind: ReachabilityFixKind::CustomDomain,
                label: "Add a domain to this environment".into(),
                href: None,
                command: None,
                connector_id: None,
                hostname: None,
            }],
        };
        let data = notification(3, &warning);
        assert_eq!(data.title, "Make shop-production reachable");
        assert!(matches!(data.notification_type, NotificationType::Info));
        assert_eq!(data.severity.as_deref(), Some("info"));
        assert!(!data.message.contains("only resolves to this computer"));
        assert!(data.message.contains("add a domain to this environment"));
        assert_eq!(
            data.metadata.get("environment_id").map(String::as_str),
            Some("9")
        );
        // What a route filtered by project, environment or source matches on.
        assert_eq!(data.project_id, Some(3));
        assert_eq!(data.environment_id, Some(9));
        assert_eq!(data.source, Some(NotificationSource::Platform));
        assert!(data.extra_sources.is_empty());
        assert!(
            !data.bypass_throttling,
            "the episode decides, not the caller"
        );
    }

    /// A redeployment that stops the running version first leaves the current
    /// deployment without a live container until the new one is promoted. A
    /// game server must not read as a website nobody can reach in between.
    #[tokio::test]
    async fn a_deployment_without_a_web_port_stays_one_while_it_is_replaced() {
        use sea_orm::{ActiveModelTrait, Set};
        use temps_entities::{environments, projects};

        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(error) => {
                eprintln!("Docker/Postgres unavailable; skipping web port test: {error}");
                return;
            }
        };
        let db = test_db.connection_arc();
        let now = Utc::now();
        let project = projects::ActiveModel {
            name: Set("Arena".into()),
            repo_name: Set("arena".into()),
            repo_owner: Set("owner".into()),
            slug: Set("arena".into()),
            preset: Set(temps_entities::preset::Preset::DockerCompose),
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
            subdomain: Set("arena-production".into()),
            host: Set(String::new()),
            upstreams: Set(Default::default()),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        }
        .insert(db.as_ref())
        .await
        .expect("environment");

        // (container port, removed, no web port)
        let cases = [
            (Some(None), false, true),
            (Some(None), true, true),
            (Some(Some(3000)), false, false),
            (Some(Some(3000)), true, false),
            // Nothing recorded says nothing about a port.
            (None, false, false),
        ];
        for (index, (container, removed, expected)) in cases.into_iter().enumerate() {
            let deployment = deployments::ActiveModel {
                project_id: Set(project.id),
                environment_id: Set(environment.id),
                slug: Set(format!("arena-{index}")),
                state: Set("completed".into()),
                metadata: Set(Some(deployments::DeploymentMetadata::default())),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(db.as_ref())
            .await
            .expect("deployment");
            if let Some(port) = container {
                deployment_containers::ActiveModel {
                    deployment_id: Set(deployment.id),
                    container_id: Set(format!("container-{index}")),
                    container_name: Set(format!("container-{index}")),
                    container_port: Set(port),
                    created_at: Set(now),
                    deployed_at: Set(now),
                    deleted_at: Set(removed.then_some(now)),
                    ..Default::default()
                }
                .insert(db.as_ref())
                .await
                .expect("container");
            }
            assert_eq!(
                is_portless(db.as_ref(), deployment.id)
                    .await
                    .expect("web port"),
                expected,
                "container {container:?}, removed: {removed}"
            );
        }
    }
}
