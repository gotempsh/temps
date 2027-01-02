// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Pools, claims and their states.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::sync::{Arc, RwLock};

use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, ConnectionTrait,
    DatabaseConnection, DatabaseTransaction, EntityTrait, QueryFilter, QueryOrder, QuerySelect,
    SqlErr, TransactionTrait,
};
use temps_core::public_ports::PublicPortsHost;
use temps_entities::public_port_pools::{self, PoolRange, PoolRanges};
use temps_entities::workload_public_ports::{self as claims, PublicPortState, PublicPortTransport};
use temps_entities::{environments, projects, service_members};
use temps_host_policy::LocalHostPolicy;
use temps_workload::WorkloadRef;

use crate::adapter::{PortsWorkload, Republish, ServerPin, WorkloadPortsAdapter};
use crate::error::{PortHolder, PublicPortError};
use crate::pool;
use crate::server::{self, on_server, ControlPlane, Server};

/// Ports one workload may hold, counting TCP and UDP apart.
pub const MAX_CLAIMS_PER_WORKLOAD: usize = 32;

/// Longest claim name.
pub const MAX_NAME_LEN: usize = 32;

/// How often an automatic assignment that lost its port to another claim is
/// tried again.
const ASSIGN_ATTEMPTS: usize = 5;

/// `pg_advisory_xact_lock` key that makes a pool change and the claims on it
/// take turns ("TEMPPORT"), so a pool cannot shrink under a claim being made,
/// nor its address change under a deployment about to publish there.
pub(crate) const POOL_LOCK_KEY: i64 = 0x5445_4D50_504F_5254;

/// A port somebody asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewClaim {
    pub name: String,
    pub service_name: Option<String>,
    /// One row each; the same public port on all of them.
    pub transports: Vec<PublicPortTransport>,
    pub container_port: u16,
    /// `None` takes the container's port when it is free in the pool, and the
    /// lowest free one otherwise.
    pub public_port: Option<u16>,
    /// The server to hold the port on (`Some(None)` is the control plane),
    /// for a workload that is not tied to one yet.
    pub node: Option<Option<i32>>,
    /// The caller knows which of the workload's protections do not apply.
    pub acknowledge_unprotected: bool,
}

/// One binding a deployment has to publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedPort {
    pub claim_id: i64,
    pub name: String,
    pub service_name: Option<String>,
    pub transport: PublicPortTransport,
    pub container_port: u16,
    pub public_port: u16,
    pub publish_address: Ipv4Addr,
    pub node_id: Option<i32>,
}

/// How a deployment that took ports up ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Its container runs and publishes them, and no older one is left.
    Published,
    /// It failed or was cancelled.
    Failed {
        reason: String,
        /// The deployment that runs now, with the ports it had: the one
        /// before it, which never stopped or was started again. `None` when
        /// nothing runs.
        serving: Option<i32>,
    },
}

/// What removing a claim did.
#[derive(Debug)]
pub enum Removal {
    /// Nothing published it: the port is free.
    Freed(claims::Model),
    /// Its container is being recreated without it.
    Releasing(claims::Model),
    /// Recreating it did not start, so the port is still held, and may still
    /// be open. Its row says why, and it can be removed again.
    Stuck {
        claim: claims::Model,
        error: PublicPortError,
    },
}

impl Removal {
    pub fn claim(&self) -> &claims::Model {
        match self {
            Self::Freed(claim) | Self::Releasing(claim) | Self::Stuck { claim, .. } => claim,
        }
    }
}

/// Ports just claimed.
#[derive(Debug, Clone)]
pub struct Claimed {
    /// One per transport.
    pub claims: Vec<claims::Model>,
    /// The server they are on, as the claim saw it.
    pub server: Server,
}

/// Who holds a port, for the server's page.
#[derive(Debug, Clone, PartialEq)]
pub struct HeldPort {
    pub claim: claims::Model,
    pub project_name: String,
    pub project_slug: String,
    pub environment_name: Option<String>,
}

/// An administrator's change to one server's pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolChange {
    pub ranges: Vec<PoolRange>,
    /// The [`Server::pool_revision`] it was made from, to refuse it when the
    /// pool changed since. `None` replaces whatever is there.
    pub revision: Option<i64>,
    pub publish_address: Option<String>,
    pub public_address: Option<String>,
}

/// A workload with everything its public ports page shows.
#[derive(Debug, Clone)]
pub struct WorkloadPorts {
    pub workload: PortsWorkload,
    pub noun: &'static str,
    pub server: Server,
    /// Why no port can be claimed for it now.
    pub refusal: Option<server::ServerRefusal>,
    pub claims: Vec<claims::Model>,
}

pub struct PublicPortService {
    db: Arc<DatabaseConnection>,
    control_plane: ControlPlane,
    adapters: RwLock<HashMap<&'static str, Arc<dyn WorkloadPortsAdapter>>>,
}

impl PublicPortService {
    /// `host` is this process's own gate and `policy` its host policy file;
    /// workers report theirs.
    pub fn new(
        db: Arc<DatabaseConnection>,
        host: PublicPortsHost,
        policy: LocalHostPolicy,
    ) -> Self {
        Self {
            db,
            control_plane: ControlPlane { host, policy },
            adapters: RwLock::new(HashMap::new()),
        }
    }

    /// Adds a workload kind. Called once per kind while the server starts.
    pub fn register(&self, adapter: Arc<dyn WorkloadPortsAdapter>) {
        self.adapters
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(adapter.kind().as_str(), adapter);
    }

    fn adapter(
        &self,
        workload: WorkloadRef,
    ) -> Result<Arc<dyn WorkloadPortsAdapter>, PublicPortError> {
        self.adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(workload.kind.as_str())
            .cloned()
            .ok_or(PublicPortError::KindNotSupported {
                kind: workload.kind,
            })
    }

    /// Whether the control plane's own gate is on. Off, nothing new opens
    /// anywhere.
    pub fn enabled(&self) -> bool {
        self.control_plane.host.enabled
    }

    // ---------------------------------------------------------------- claims

    pub async fn status(&self, workload: WorkloadRef) -> Result<WorkloadPorts, PublicPortError> {
        let adapter = self.adapter(workload)?;
        let described = adapter.load(workload.id).await?;
        let claims = self.claims_of(self.db.as_ref(), workload).await?;
        // Its claims say where it is before its settings do.
        let node = claims
            .first()
            .map_or_else(|| described.server.default_server(), |claim| claim.node_id);
        let server = server::load(self.db.as_ref(), &self.control_plane, node).await?;
        Ok(WorkloadPorts {
            refusal: server.refuses_claims(self.enabled()),
            noun: adapter.noun(),
            workload: described,
            server,
            claims,
        })
    }

    /// Claims a port, on each transport asked for, all or none.
    pub async fn claim(
        &self,
        workload: WorkloadRef,
        request: NewClaim,
    ) -> Result<Claimed, PublicPortError> {
        let adapter = self.adapter(workload)?;
        let described = adapter.load(workload.id).await?;
        let noun = adapter.noun();
        let request = validated(noun, &described, request)?;
        if let Some(blocker) = described.blockers.first() {
            return Err(PublicPortError::Blocked {
                noun,
                name: described.name.clone(),
                code: blocker.code,
                reason: blocker.reason.clone(),
            });
        }
        if !described.unprotected_by.is_empty() && !request.acknowledge_unprotected {
            return Err(PublicPortError::NotAcknowledged {
                noun,
                name: described.name.clone(),
                protections: described.unprotected_by.join(", "),
            });
        }
        let existing = self.claims_of(self.db.as_ref(), workload).await?;
        let node = self.server_for(noun, &described, &existing, request.node)?;
        let server = server::load(self.db.as_ref(), &self.control_plane, node).await?;
        if let Some(refusal) = server.refuses_claims(self.enabled()) {
            return Err(PublicPortError::Unavailable {
                server: server.name,
                refusal,
            });
        }

        let mut attempt = 1;
        loop {
            match self
                .try_claim(adapter.as_ref(), &described, &server, &request)
                .await
            {
                // Somebody took the port this picked between the read and the
                // insert. Pick again; a port the caller named is theirs to
                // change.
                Err(PublicPortError::PortTaken { .. })
                    if request.public_port.is_none() && attempt < ASSIGN_ATTEMPTS =>
                {
                    attempt += 1;
                }
                result => return result,
            }
        }
    }

    fn server_for(
        &self,
        noun: &'static str,
        workload: &PortsWorkload,
        existing: &[claims::Model],
        asked: Option<Option<i32>>,
    ) -> Result<Option<i32>, PublicPortError> {
        let fixed = existing
            .first()
            .map(|claim| claim.node_id)
            .or(match workload.server {
                ServerPin::Fixed(node) => Some(node),
                ServerPin::Free { .. } => None,
            });
        match (fixed, asked) {
            (Some(fixed), Some(asked)) if fixed != asked => Err(PublicPortError::InvalidClaim {
                noun,
                id: workload.workload.id,
                reason: format!(
                    "it runs on server {}, so its ports can only be there",
                    fixed.unwrap_or_default()
                ),
            }),
            (Some(fixed), _) => Ok(fixed),
            (None, Some(asked)) => Ok(asked),
            (None, None) => Ok(workload.server.default_server()),
        }
    }

    async fn try_claim(
        &self,
        adapter: &dyn WorkloadPortsAdapter,
        workload: &PortsWorkload,
        server: &Server,
        request: &NewClaim,
    ) -> Result<Claimed, PublicPortError> {
        let noun = adapter.noun();
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("starting a public port claim"))?;
        // The workload's own lock first, as everything else that changes its
        // settings takes it, then the pool's.
        adapter
            .pin(&txn, workload.workload.id, server.node_id)
            .await?;
        lock(&txn, POOL_LOCK_KEY).await?;
        if request.transports.contains(&PublicPortTransport::Tcp) {
            // Choosing a database cluster's ports reads the claims under this
            // one, so neither takes a port the other is taking.
            lock(&txn, service_members::PORT_LOCK_KEY).await?;
        }
        // Read again under the lock: the pool may have shrunk since.
        let server = server::load(&txn, &self.control_plane, server.node_id).await?;
        if let Some(refusal) = server.refuses_claims(self.enabled()) {
            return Err(PublicPortError::Unavailable {
                server: server.name,
                refusal,
            });
        }
        let mine = self.claims_of(&txn, workload.workload).await?;
        if mine.len() + request.transports.len() > MAX_CLAIMS_PER_WORKLOAD {
            return Err(PublicPortError::InvalidClaim {
                noun,
                id: workload.workload.id,
                reason: format!(
                    "it can hold at most {MAX_CLAIMS_PER_WORKLOAD} public ports, counting TCP \
                     and UDP apart"
                ),
            });
        }
        if let Some(other) = mine.iter().find(|claim| claim.node_id != server.node_id) {
            return Err(PublicPortError::InvalidClaim {
                noun,
                id: workload.workload.id,
                reason: format!(
                    "it already has a public port on server {}",
                    other.node_id.unwrap_or_default()
                ),
            });
        }

        let taken = self.taken_ports(&txn, &server, &request.transports).await?;
        let port = match request.public_port {
            Some(port) => {
                if !pool::holds(&server.ranges, port) {
                    return Err(PublicPortError::OutsidePool {
                        port,
                        server: server.name.clone(),
                        pool: pool::describe(&server.ranges),
                    });
                }
                if let Some((transport, holder)) = taken.get(&port) {
                    return Err(PublicPortError::PortTaken {
                        port,
                        transport: *transport,
                        server: server.name.clone(),
                        holder: holder.clone(),
                    });
                }
                port
            }
            None => self.assign(&server, &taken, request).ok_or_else(|| {
                PublicPortError::PoolExhausted {
                    server: server.name.clone(),
                    pool: pool::describe(&server.ranges),
                }
            })?,
        };
        if let Some(transport) = self.in_use_here(&server, port, &request.transports) {
            return Err(PublicPortError::PortTaken {
                port,
                transport,
                server: server.name.clone(),
                holder: PortHolder::OtherProcess,
            });
        }

        let now = chrono::Utc::now();
        let mut made = Vec::with_capacity(request.transports.len());
        for transport in &request.transports {
            let inserted = claims::ActiveModel {
                workload_kind: Set(workload.workload.kind.as_str().to_string()),
                workload_id: Set(workload.workload.id),
                project_id: Set(workload.project_id),
                environment_id: Set(workload.environment_id),
                node_id: Set(server.node_id),
                transport: Set(*transport),
                public_port: Set(i32::from(port)),
                container_port: Set(i32::from(request.container_port)),
                service_name: Set(request.service_name.clone()),
                name: Set(request.name.clone()),
                state: Set(PublicPortState::Pending),
                state_reason: Set(None),
                deployment_id: Set(None),
                created_at: Set(now),
                updated_at: Set(now),
                ..Default::default()
            }
            .insert(&txn)
            .await;
            match inserted {
                Ok(claim) => made.push(claim),
                // The pool lock makes claims take turns, so this is only a
                // writer that does not take it. The index still decides.
                Err(error)
                    if matches!(error.sql_err(), Some(SqlErr::UniqueConstraintViolation(_))) =>
                {
                    return Err(PublicPortError::PortTaken {
                        port,
                        transport: *transport,
                        server: server.name.clone(),
                        holder: PortHolder::OtherProcess,
                    });
                }
                Err(source) => {
                    return Err(PublicPortError::Database {
                        operation: "storing a public port claim",
                        source,
                    })
                }
            }
        }
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing a public port claim"))?;
        Ok(Claimed {
            claims: made,
            server,
        })
    }

    /// A free port, skipping ones another process on this host holds.
    fn assign(
        &self,
        server: &Server,
        taken: &BTreeMap<u16, (PublicPortTransport, PortHolder)>,
        request: &NewClaim,
    ) -> Option<u16> {
        let taken: BTreeSet<u16> = taken.keys().copied().collect();
        let port = pool::free(&server.ranges, &taken, request.container_port).find(|port| {
            self.in_use_here(server, *port, &request.transports)
                .is_none()
        });
        port
    }

    /// The transport on which another process of this machine already listens
    /// on `port`. Only the control plane can look; a worker's conflict is
    /// reported by the deployment.
    fn in_use_here(
        &self,
        server: &Server,
        port: u16,
        transports: &[PublicPortTransport],
    ) -> Option<PublicPortTransport> {
        if server.node_id.is_some() {
            return None;
        }
        let address = (server.publish_address()?, port);
        transports.iter().copied().find(|transport| {
            let bound = match transport {
                PublicPortTransport::Tcp => std::net::TcpListener::bind(address).map(drop),
                PublicPortTransport::Udp => std::net::UdpSocket::bind(address).map(drop),
            };
            matches!(bound, Err(error) if error.kind() == std::io::ErrorKind::AddrInUse)
        })
    }

    /// Every port held on `server` for any of `transports`, with who holds it.
    async fn taken_ports(
        &self,
        txn: &DatabaseTransaction,
        server: &Server,
        transports: &[PublicPortTransport],
    ) -> Result<BTreeMap<u16, (PublicPortTransport, PortHolder)>, PublicPortError> {
        let mut taken = BTreeMap::new();
        // Database clusters publish TCP ports from 6000 upwards. The same
        // server may bind them on another address, but a game that takes one
        // would block the cluster from ever moving here.
        if transports.contains(&PublicPortTransport::Tcp) {
            let members: Vec<Option<i32>> = service_members::Entity::find()
                .select_only()
                .column(service_members::Column::Port)
                .filter(service_members::Column::Port.is_not_null())
                .into_tuple()
                .all(txn)
                .await
                .map_err(PublicPortError::db("reading the database clusters' ports"))?;
            for port in members.into_iter().flatten() {
                if let Ok(port) = u16::try_from(port) {
                    taken.insert(
                        port,
                        (PublicPortTransport::Tcp, PortHolder::DatabaseCluster),
                    );
                }
            }
        }
        let held: Vec<(claims::Model, Option<projects::Model>)> = claims::Entity::find()
            .find_also_related(projects::Entity)
            .filter(on_server(claims::Column::NodeId, server.node_id))
            .filter(claims::Column::Transport.is_in(transports.iter().copied()))
            .all(txn)
            .await
            .map_err(PublicPortError::db("reading the ports claimed on a server"))?;
        for (claim, project) in held {
            if let Ok(port) = u16::try_from(claim.public_port) {
                let holder = PortHolder::Project {
                    project_id: claim.project_id,
                    name: project.map(|project| project.name).unwrap_or_default(),
                };
                taken.insert(port, (claim.transport, holder));
            }
        }
        Ok(taken)
    }

    /// Gives a port up. One that a container may publish stays held until a
    /// container without it has replaced that one.
    pub async fn remove(
        &self,
        workload: WorkloadRef,
        port_id: i64,
    ) -> Result<Removal, PublicPortError> {
        let adapter = self.adapter(workload)?;
        let claim = self
            .start_removal(adapter.as_ref(), workload, port_id)
            .await?;
        let Some(claim) = claim.releasing else {
            return Ok(Removal::Freed(claim.row));
        };
        self.release(adapter.as_ref(), workload, claim).await
    }

    /// Gets `claim`, which is being given up, out of the container that
    /// publishes it.
    async fn release(
        &self,
        adapter: &dyn WorkloadPortsAdapter,
        workload: WorkloadRef,
        claim: claims::Model,
    ) -> Result<Removal, PublicPortError> {
        match adapter.republish(workload.id).await {
            Ok(Republish::Started) => Ok(Removal::Releasing(claim)),
            Ok(Republish::NothingRunning) => {
                self.delete_releasing(claim.id).await?;
                Ok(Removal::Freed(claim))
            }
            Err(error) => {
                // Still held, and the row says why, so the page does not show
                // a port that is closing when nothing is closing it.
                let reason = error.to_string();
                claims::Entity::update_many()
                    .col_expr(
                        claims::Column::StateReason,
                        Expr::value(Some(reason.clone())),
                    )
                    .filter(claims::Column::Id.eq(claim.id))
                    .filter(claims::Column::State.eq(PublicPortState::Releasing))
                    .exec(self.db.as_ref())
                    .await
                    .map_err(PublicPortError::db(
                        "recording why a public port stays open",
                    ))?;
                Ok(Removal::Stuck {
                    claim,
                    error: PublicPortError::RepublishFailed {
                        noun: adapter.noun(),
                        id: workload.id,
                        reason,
                    },
                })
            }
        }
    }

    /// Goes on with the removals from before `started_before` that nothing is
    /// working on, because the process died between giving the port up and
    /// asking for a container without it. Asking twice is harmless: a
    /// deployment that is under way already counts. One that cannot be
    /// started says so on the port, and is not tried again by itself.
    pub async fn resume_removals(
        &self,
        started_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<Removal>, PublicPortError> {
        let waiting = claims::Entity::find()
            .filter(claims::Column::State.eq(PublicPortState::Releasing))
            .filter(claims::Column::StateReason.is_null())
            .filter(claims::Column::UpdatedAt.lt(started_before))
            .order_by_asc(claims::Column::Id)
            .all(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading the public ports being closed"))?;
        let adapters: Vec<_> = self
            .adapters
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let mut resumed = Vec::with_capacity(waiting.len());
        for claim in waiting {
            let Some(adapter) = adapters
                .iter()
                .find(|adapter| adapter.kind().as_str() == claim.workload_kind)
            else {
                continue;
            };
            let workload = WorkloadRef::new(adapter.kind(), claim.workload_id);
            resumed.push(self.release(adapter.as_ref(), workload, claim).await?);
        }
        Ok(resumed)
    }

    async fn start_removal(
        &self,
        adapter: &dyn WorkloadPortsAdapter,
        workload: WorkloadRef,
        port_id: i64,
    ) -> Result<StartedRemoval, PublicPortError> {
        let noun = adapter.noun();
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("starting to remove a public port"))?;
        let claim = claims::Entity::find_by_id(port_id)
            .filter(of_workload(workload))
            .lock_exclusive()
            .one(&txn)
            .await
            .map_err(PublicPortError::db("reading a public port"))?
            .ok_or(PublicPortError::ClaimNotFound {
                noun,
                id: workload.id,
                port_id,
            })?;
        // That one's container has the port. Freeing it would leave it open
        // with nobody holding it, and a redeploy of what serves now would
        // cancel that deployment. `take_up` waits for this row, so no other
        // deployment can publish it from here on.
        if let Some(deployment_id) = claim.deployment_id {
            if adapter
                .is_deploying(&txn, workload.id, deployment_id)
                .await?
            {
                return Err(PublicPortError::StillDeploying {
                    noun,
                    id: workload.id,
                    port: claim.public_port,
                    deployment_id,
                });
            }
        }
        let started = if claim.deployment_id.is_none() {
            claims::Entity::delete_by_id(port_id)
                .exec(&txn)
                .await
                .map_err(PublicPortError::db("removing a public port"))?;
            StartedRemoval {
                row: claim,
                releasing: None,
            }
        } else {
            let mut releasing: claims::ActiveModel = claim.clone().into();
            releasing.state = Set(PublicPortState::Releasing);
            releasing.state_reason = Set(None);
            releasing.updated_at = Set(chrono::Utc::now());
            let releasing = releasing
                .update(&txn)
                .await
                .map_err(PublicPortError::db("releasing a public port"))?;
            StartedRemoval {
                row: claim,
                releasing: Some(releasing),
            }
        };
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing a public port's removal"))?;
        Ok(started)
    }

    async fn delete_releasing(&self, port_id: i64) -> Result<(), PublicPortError> {
        claims::Entity::delete_many()
            .filter(claims::Column::Id.eq(port_id))
            .filter(claims::Column::State.eq(PublicPortState::Releasing))
            .exec(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("freeing a released public port"))?;
        Ok(())
    }

    // ----------------------------------------------------------- deployments

    /// Whether `workload` has a claim, released ones included: its container
    /// may publish a port, so the old one has to stop before a new one starts.
    pub async fn holds_any(&self, workload: WorkloadRef) -> Result<bool, PublicPortError> {
        Ok(claims::Entity::find()
            .select_only()
            .column(claims::Column::Id)
            .filter(of_workload(workload))
            .limit(1)
            .into_tuple::<i64>()
            .one(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading a workload's public ports"))?
            .is_some())
    }

    /// The workload's own TCP ports that stop being public with its next
    /// deployment.
    pub async fn closing_tcp(&self, workload: WorkloadRef) -> Result<Vec<u16>, PublicPortError> {
        let closing = Condition::all().add(claims::Column::State.eq(PublicPortState::Releasing));
        self.tcp_ports_where(workload, closing).await
    }

    /// The workload's own TCP ports that are public, are about to be, or
    /// are being closed.
    pub async fn tcp_ports(&self, workload: WorkloadRef) -> Result<Vec<u16>, PublicPortError> {
        self.tcp_ports_where(workload, Condition::all()).await
    }

    async fn tcp_ports_where(
        &self,
        workload: WorkloadRef,
        filter: Condition,
    ) -> Result<Vec<u16>, PublicPortError> {
        let ports: Vec<i32> = claims::Entity::find()
            .select_only()
            .column(claims::Column::ContainerPort)
            .filter(of_workload(workload))
            .filter(claims::Column::Transport.eq(PublicPortTransport::Tcp))
            .filter(filter)
            .into_tuple()
            .all(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading a workload's TCP ports"))?;
        // The column is checked to be a port by the database.
        Ok(ports
            .into_iter()
            .filter_map(|port| u16::try_from(port).ok())
            .collect())
    }

    /// Why the ports `workload` holds cannot be published now, if they
    /// cannot. Asked before anything running is touched.
    pub async fn check(&self, workload: WorkloadRef) -> Result<(), PublicPortError> {
        let wanted = self.wanted_by(self.db.as_ref(), workload).await?;
        self.publishable(self.db.as_ref(), &wanted).await.map(drop)
    }

    /// The bindings `deployment_id` must publish, recorded as its own. From
    /// here on removing one of them takes a redeploy. Empty when the workload
    /// holds none, or is only releasing them.
    pub async fn take_up(
        &self,
        workload: WorkloadRef,
        deployment_id: i32,
    ) -> Result<Vec<PublishedPort>, PublicPortError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("taking up public ports"))?;
        // Before the rows, as in `try_claim`. A change of the address either
        // is read here or finds this deployment in the rows, and is refused.
        lock(&txn, POOL_LOCK_KEY).await?;
        // Locked, so a claim being removed is either seen as released here or
        // sees this deployment in its row.
        let wanted = claims::Entity::find()
            .filter(of_workload(workload))
            .filter(claims::Column::State.ne(PublicPortState::Releasing))
            .order_by_asc(claims::Column::Id)
            .lock_exclusive()
            .all(&txn)
            .await
            .map_err(PublicPortError::db("reading the ports to publish"))?;
        let Some(address) = self.publishable(&txn, &wanted).await? else {
            return Ok(Vec::new());
        };
        claims::Entity::update_many()
            .col_expr(
                claims::Column::DeploymentId,
                Expr::value(Some(deployment_id)),
            )
            .col_expr(claims::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            .filter(claims::Column::Id.is_in(wanted.iter().map(|claim| claim.id)))
            .exec(&txn)
            .await
            .map_err(PublicPortError::db("recording who publishes public ports"))?;
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing the ports taken up"))?;
        Ok(wanted
            .into_iter()
            .filter_map(|claim| {
                // The columns are checked to be ports by the database.
                Some(PublishedPort {
                    claim_id: claim.id,
                    container_port: u16::try_from(claim.container_port).ok()?,
                    public_port: u16::try_from(claim.public_port).ok()?,
                    name: claim.name,
                    service_name: claim.service_name,
                    transport: claim.transport,
                    publish_address: address,
                    node_id: claim.node_id,
                })
            })
            .collect())
    }

    async fn wanted_by<C: ConnectionTrait>(
        &self,
        conn: &C,
        workload: WorkloadRef,
    ) -> Result<Vec<claims::Model>, PublicPortError> {
        claims::Entity::find()
            .filter(of_workload(workload))
            .filter(claims::Column::State.ne(PublicPortState::Releasing))
            .all(conn)
            .await
            .map_err(PublicPortError::db("reading the ports to publish"))
    }

    /// The address `wanted` is published on, or why it cannot be. `None` when
    /// there is nothing to publish, which needs no gate: that is how ports
    /// are closed after it was turned off.
    async fn publishable<C: ConnectionTrait>(
        &self,
        conn: &C,
        wanted: &[claims::Model],
    ) -> Result<Option<Ipv4Addr>, PublicPortError> {
        let Some(first) = wanted.first() else {
            return Ok(None);
        };
        let server = server::load(conn, &self.control_plane, first.node_id).await?;
        match (
            server.refuses_publishing(self.enabled()),
            server.publish_address(),
        ) {
            (None, Some(address)) => Ok(Some(address)),
            (Some(refusal), _) => Err(PublicPortError::Unavailable {
                server: server.name,
                refusal,
            }),
            (None, None) => Err(PublicPortError::Unavailable {
                server: server.name,
                refusal: server::ServerRefusal::NoAddress,
            }),
        }
    }

    /// Records how `deployment_id` ended. Safe to repeat, and a deployment
    /// that took nothing up changes only ports being released.
    pub async fn settle(
        &self,
        workload: WorkloadRef,
        deployment_id: i32,
        outcome: &Outcome,
    ) -> Result<(), PublicPortError> {
        let now = chrono::Utc::now();
        let taken_up = || {
            Condition::all()
                .add(of_workload(workload))
                .add(claims::Column::DeploymentId.eq(deployment_id))
        };
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("settling public ports"))?;
        match outcome {
            Outcome::Published => {
                claims::Entity::update_many()
                    .col_expr(claims::Column::State, active_value(PublicPortState::Active))
                    .col_expr(claims::Column::StateReason, Expr::value(None::<String>))
                    .col_expr(claims::Column::UpdatedAt, Expr::value(now))
                    .filter(taken_up())
                    .filter(claims::Column::State.ne(PublicPortState::Releasing))
                    .exec(&txn)
                    .await
                    .map_err(PublicPortError::db("marking public ports open"))?;
                // A port released before this deployment took its own up is
                // published by nobody now. One released after that is still
                // in this deployment's container.
                claims::Entity::delete_many()
                    .filter(of_workload(workload))
                    .filter(claims::Column::State.eq(PublicPortState::Releasing))
                    .filter(claims::Column::DeploymentId.lt(deployment_id))
                    .exec(&txn)
                    .await
                    .map_err(PublicPortError::db("freeing released public ports"))?;
                // And one only the version before published, such as when
                // this one runs no container at all.
                claims::Entity::update_many()
                    .col_expr(
                        claims::Column::State,
                        active_value(PublicPortState::Pending),
                    )
                    .col_expr(claims::Column::StateReason, Expr::value(None::<String>))
                    .col_expr(claims::Column::DeploymentId, Expr::value(None::<i32>))
                    .col_expr(claims::Column::UpdatedAt, Expr::value(now))
                    .filter(of_workload(workload))
                    .filter(claims::Column::DeploymentId.lt(deployment_id))
                    .exec(&txn)
                    .await
                    .map_err(PublicPortError::db("marking public ports closed"))?;
            }
            Outcome::Failed { reason, serving } => {
                // With the previous version back, its ports are open again and
                // only the new ones failed. Without it nothing is open.
                let failed = if let Some(serving) = serving {
                    // Published by that one, as before.
                    claims::Entity::update_many()
                        .col_expr(claims::Column::DeploymentId, Expr::value(Some(*serving)))
                        .col_expr(claims::Column::StateReason, Expr::value(None::<String>))
                        .filter(taken_up())
                        .filter(
                            claims::Column::State
                                .is_in([PublicPortState::Active, PublicPortState::Releasing]),
                        )
                        .exec(&txn)
                        .await
                        .map_err(PublicPortError::db("giving public ports back"))?;
                    // A port being closed is still in that version's
                    // container: the row says so, and can be removed again.
                    claims::Entity::update_many()
                        .col_expr(
                            claims::Column::StateReason,
                            Expr::value(Some(format!(
                                "Still open: the deployment that was to close it failed. {reason}"
                            ))),
                        )
                        .filter(of_workload(workload))
                        .filter(claims::Column::State.eq(PublicPortState::Releasing))
                        .filter(claims::Column::DeploymentId.lte(deployment_id))
                        .exec(&txn)
                        .await
                        .map_err(PublicPortError::db("recording why public ports stay open"))?;
                    taken_up().add(
                        claims::Column::State
                            .is_in([PublicPortState::Pending, PublicPortState::Failed]),
                    )
                } else {
                    claims::Entity::delete_many()
                        .filter(of_workload(workload))
                        .filter(claims::Column::State.eq(PublicPortState::Releasing))
                        .filter(claims::Column::DeploymentId.lte(deployment_id))
                        .exec(&txn)
                        .await
                        .map_err(PublicPortError::db("freeing released public ports"))?;
                    // Also the ports the stopped version published, when this
                    // deployment never got as far as taking them up. Not those
                    // a later deployment has taken up since.
                    Condition::all()
                        .add(of_workload(workload))
                        .add(claims::Column::DeploymentId.lte(deployment_id))
                };
                claims::Entity::update_many()
                    .col_expr(claims::Column::State, active_value(PublicPortState::Failed))
                    .col_expr(
                        claims::Column::StateReason,
                        Expr::value(Some(reason.clone())),
                    )
                    .col_expr(claims::Column::DeploymentId, Expr::value(None::<i32>))
                    .col_expr(claims::Column::UpdatedAt, Expr::value(now))
                    .filter(failed)
                    .exec(&txn)
                    .await
                    .map_err(PublicPortError::db("marking public ports failed"))?;
            }
        }
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing settled public ports"))?;
        Ok(())
    }

    /// Says why the ports `deployment_id` took up are closed while they are
    /// not settled yet. Settling them clears it.
    pub async fn explain(
        &self,
        workload: WorkloadRef,
        deployment_id: i32,
        reason: &str,
    ) -> Result<(), PublicPortError> {
        claims::Entity::update_many()
            .col_expr(
                claims::Column::StateReason,
                Expr::value(Some(reason.to_string())),
            )
            .col_expr(claims::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            .filter(of_workload(workload))
            .filter(claims::Column::DeploymentId.eq(deployment_id))
            .filter(claims::Column::State.ne(PublicPortState::Releasing))
            .exec(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("explaining closed public ports"))?;
        Ok(())
    }

    /// The workload was torn down and runs nowhere: its ports wait for the
    /// next deployment, and released ones are free.
    pub async fn stopped(&self, workload: WorkloadRef) -> Result<(), PublicPortError> {
        // Together: freeing some and leaving the others to a deployment that
        // is gone would show ports as open that nothing publishes.
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("closing a workload's public ports"))?;
        claims::Entity::delete_many()
            .filter(of_workload(workload))
            .filter(claims::Column::State.eq(PublicPortState::Releasing))
            .exec(&txn)
            .await
            .map_err(PublicPortError::db("freeing released public ports"))?;
        claims::Entity::update_many()
            .col_expr(
                claims::Column::State,
                active_value(PublicPortState::Pending),
            )
            .col_expr(claims::Column::StateReason, Expr::value(None::<String>))
            .col_expr(claims::Column::DeploymentId, Expr::value(None::<i32>))
            .col_expr(claims::Column::UpdatedAt, Expr::value(chrono::Utc::now()))
            .filter(of_workload(workload))
            .filter(claims::Column::DeploymentId.is_not_null())
            .exec(&txn)
            .await
            .map_err(PublicPortError::db("marking public ports closed"))?;
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing closed public ports"))?;
        Ok(())
    }

    async fn claims_of<C: ConnectionTrait>(
        &self,
        conn: &C,
        workload: WorkloadRef,
    ) -> Result<Vec<claims::Model>, PublicPortError> {
        claims::Entity::find()
            .filter(of_workload(workload))
            .order_by_asc(claims::Column::PublicPort)
            .order_by_asc(claims::Column::Id)
            .all(conn)
            .await
            .map_err(PublicPortError::db("reading a workload's public ports"))
    }

    /// Ports still open although this process no longer opens any, for the
    /// startup log.
    pub async fn open_while_off(&self) -> Result<Vec<claims::Model>, PublicPortError> {
        if self.enabled() {
            return Ok(Vec::new());
        }
        claims::Entity::find()
            .filter(
                claims::Column::State.is_in([PublicPortState::Active, PublicPortState::Releasing]),
            )
            .order_by_asc(claims::Column::PublicPort)
            .all(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading the public ports still open"))
    }

    // ----------------------------------------------------------------- pools

    /// Every server with its pool, and the ports held on each.
    pub async fn servers(&self) -> Result<Vec<(Server, Vec<HeldPort>)>, PublicPortError> {
        let servers = server::load_all(self.db.as_ref(), &self.control_plane).await?;
        let mut held = self.held_ports(None).await?;
        Ok(servers
            .into_iter()
            .map(|server| {
                let ports = held.remove(&server.node_id).unwrap_or_default();
                (server, ports)
            })
            .collect())
    }

    pub async fn server(
        &self,
        node_id: Option<i32>,
    ) -> Result<(Server, Vec<HeldPort>), PublicPortError> {
        let server = server::load(self.db.as_ref(), &self.control_plane, node_id).await?;
        Ok((server, self.held_on(node_id).await?))
    }

    /// The ports held on one server.
    pub async fn held_on(&self, node_id: Option<i32>) -> Result<Vec<HeldPort>, PublicPortError> {
        Ok(self
            .held_ports(Some(node_id))
            .await?
            .remove(&node_id)
            .unwrap_or_default())
    }

    async fn held_ports(
        &self,
        server: Option<Option<i32>>,
    ) -> Result<HashMap<Option<i32>, Vec<HeldPort>>, PublicPortError> {
        let mut query = claims::Entity::find()
            .select_also(projects::Entity)
            .join(
                sea_orm::JoinType::LeftJoin,
                sea_orm::RelationTrait::def(&claims::Relation::Project),
            )
            .order_by_asc(claims::Column::PublicPort)
            .order_by_asc(claims::Column::Id);
        if let Some(node_id) = server {
            query = query.filter(on_server(claims::Column::NodeId, node_id));
        }
        let rows = query
            .all(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading the ports claimed on servers"))?;
        let names: HashMap<i32, String> = environments::Entity::find()
            .select_only()
            .column(environments::Column::Id)
            .column(environments::Column::Name)
            .filter(
                environments::Column::Id
                    .is_in(rows.iter().filter_map(|(claim, _)| claim.environment_id)),
            )
            .into_tuple::<(i32, String)>()
            .all(self.db.as_ref())
            .await
            .map_err(PublicPortError::db("reading who holds public ports"))?
            .into_iter()
            .collect();
        let mut held: HashMap<Option<i32>, Vec<HeldPort>> = HashMap::new();
        for (claim, project) in rows {
            let (project_name, project_slug) = project
                .map(|project| (project.name, project.slug))
                .unwrap_or_default();
            held.entry(claim.node_id).or_default().push(HeldPort {
                environment_name: claim
                    .environment_id
                    .and_then(|environment_id| names.get(&environment_id).cloned()),
                project_name,
                project_slug,
                claim,
            });
        }
        Ok(held)
    }

    /// Replaces a server's pool. Returns it as it was before, and as it is
    /// now.
    pub async fn set_pool(
        &self,
        node_id: Option<i32>,
        change: PoolChange,
    ) -> Result<(Server, Server), PublicPortError> {
        let txn = self
            .db
            .begin()
            .await
            .map_err(PublicPortError::db("starting a port pool change"))?;
        lock(&txn, POOL_LOCK_KEY).await?;
        let before = server::load(&txn, &self.control_plane, node_id).await?;
        if change
            .revision
            .is_some_and(|revision| revision != before.pool_revision)
        {
            return Err(PublicPortError::PoolChanged {
                server: before.name,
            });
        }
        // A pool can be closed on a server that opens no ports, never opened.
        if !change.ranges.is_empty() {
            let refusal = if self.enabled() {
                before.refuses_publishing(true).filter(|refusal| {
                    // Setting the address is what fixes this one.
                    !(matches!(refusal, server::ServerRefusal::NoAddress)
                        && change.publish_address.is_some())
                })
            } else {
                Some(server::ServerRefusal::OffOnControlPlane)
            };
            if let Some(refusal) = refusal {
                return Err(PublicPortError::Unavailable {
                    server: before.name,
                    refusal,
                });
            }
        }
        let invalid = |source| PublicPortError::InvalidPool {
            server: before.name.clone(),
            source,
        };
        let ranges = pool::normalize(&change.ranges, before.ephemeral(), &before.own_ports)
            .map_err(invalid)?;
        let given = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let publish_address = given(&change.publish_address)
            .map(|address| pool::parse_publish_address(&address))
            .transpose()
            .map_err(invalid)?;
        // Only a new one: an address that is set already says nothing about
        // the ports somebody adds.
        let kept = before
            .configured_publish_address
            .as_ref()
            .and_then(|_| before.publish_address());
        if let Some(address) = publish_address.filter(|_| node_id.is_none()) {
            if kept != Some(address) && !is_local_address(address) {
                return Err(invalid(pool::PoolRefused::PublishAddress {
                    address: address.to_string(),
                    reason: "this server has no such address. Set what clients dial as the \
                             public address instead"
                        .to_string(),
                }));
            }
        }
        let public_address = given(&change.public_address)
            .map(|address| pool::parse_public_address(&address))
            .transpose()
            .map_err(invalid)?;

        let held: Vec<(i32, PublicPortTransport, Option<i32>)> = claims::Entity::find()
            .select_only()
            .column(claims::Column::PublicPort)
            .column(claims::Column::Transport)
            .column(claims::Column::DeploymentId)
            .filter(on_server(claims::Column::NodeId, node_id))
            .order_by_asc(claims::Column::PublicPort)
            .into_tuple()
            .all(&txn)
            .await
            .map_err(PublicPortError::db("reading the ports in use on a server"))?;
        let listed = |ports: Vec<&(i32, PublicPortTransport, Option<i32>)>| {
            ports
                .into_iter()
                .map(|(port, transport, _)| format!("{port}/{}", transport.as_str()))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let dropped: Vec<_> = held
            .iter()
            .filter(|(port, _, _)| {
                // One that an earlier pool held and this server already
                // dropped cannot be dropped again.
                u16::try_from(*port).is_ok_and(|port| {
                    pool::holds(&before.ranges, port) && !pool::holds(&ranges, port)
                })
            })
            .collect();
        if !dropped.is_empty() {
            return Err(PublicPortError::PoolInUse {
                server: before.name,
                ports: listed(dropped),
            });
        }
        // A container keeps the address it was created with, whatever the
        // pool says from then on.
        let new_address =
            publish_address.or_else(|| before.host.as_ref().and_then(|host| host.address));
        let bound: Vec<_> = held.iter().filter(|(_, _, by)| by.is_some()).collect();
        if let Some(address) = before
            .publish_address()
            .filter(|address| !bound.is_empty() && new_address != Some(*address))
        {
            return Err(PublicPortError::PublishAddressInUse {
                server: before.name,
                address: address.to_string(),
                ports: listed(bound),
            });
        }

        let now = chrono::Utc::now();
        let existing = public_port_pools::Entity::find()
            .filter(on_server(public_port_pools::Column::NodeId, node_id))
            .one(&txn)
            .await
            .map_err(PublicPortError::db("reading a server's port pool"))?;
        let mut row = match existing {
            Some(row) => row.into(),
            None => public_port_pools::ActiveModel {
                node_id: Set(node_id),
                created_at: Set(now),
                ..Default::default()
            },
        };
        row.ranges = Set(PoolRanges(ranges));
        row.publish_address = Set(publish_address.map(|address| address.to_string()));
        row.public_address = Set(public_address);
        row.updated_at = Set(now);
        row.save(&txn)
            .await
            .map_err(PublicPortError::db("storing a server's port pool"))?;
        let after = server::load(&txn, &self.control_plane, node_id).await?;
        txn.commit()
            .await
            .map_err(PublicPortError::db("committing a port pool change"))?;
        Ok((before, after))
    }
}

struct StartedRemoval {
    row: claims::Model,
    releasing: Option<claims::Model>,
}

fn active_value(state: PublicPortState) -> sea_orm::sea_query::SimpleExpr {
    Expr::value(state.as_str())
}

fn of_workload(workload: WorkloadRef) -> Condition {
    Condition::all()
        .add(claims::Column::WorkloadKind.eq(workload.kind.as_str()))
        .add(claims::Column::WorkloadId.eq(workload.id))
}

/// Whether this machine has `address`. In a container the host's addresses
/// are not visible, so an address the process does not have is believed.
fn is_local_address(address: Ipv4Addr) -> bool {
    let in_container = std::path::Path::new("/.dockerenv").exists()
        || std::path::Path::new("/run/.containerenv").exists();
    believable(address, in_container)
}

fn believable(address: Ipv4Addr, in_container: bool) -> bool {
    in_container
        || !matches!(
            std::net::UdpSocket::bind((address, 0)),
            Err(error) if error.kind() == std::io::ErrorKind::AddrNotAvailable
        )
}

/// Held until the transaction ends.
async fn lock(txn: &DatabaseTransaction, key: i64) -> Result<(), PublicPortError> {
    txn.execute(sea_orm::Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "SELECT pg_advisory_xact_lock($1)",
        [key.into()],
    ))
    .await
    .map_err(PublicPortError::db("locking the ports of the servers"))?;
    Ok(())
}

/// The request with its name and service checked and tidied.
fn validated(
    noun: &'static str,
    workload: &PortsWorkload,
    mut request: NewClaim,
) -> Result<NewClaim, PublicPortError> {
    let invalid = |reason: String| PublicPortError::InvalidClaim {
        noun,
        id: workload.workload.id,
        reason,
    };
    request.name = request.name.trim().to_ascii_lowercase();
    let name = &request.name;
    if name.is_empty()
        || name.len() > MAX_NAME_LEN
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(invalid(format!(
            "'{name}' is not a name for a port: use 1 to {MAX_NAME_LEN} letters, digits, '-' or \
             '_', for example 'game'"
        )));
    }
    request.transports.dedup();
    if request.transports.is_empty() {
        return Err(invalid("choose TCP, UDP or both".to_string()));
    }
    if request.container_port == 0 {
        return Err(invalid(
            "0 is not a container port: give the one the process listens on".to_string(),
        ));
    }
    request.service_name = request
        .service_name
        .map(|service| service.trim().to_string())
        .filter(|service| !service.is_empty());
    let services: Vec<&str> = workload
        .services
        .iter()
        .filter_map(|service| service.name.as_deref())
        .collect();
    match (workload.compose, &request.service_name) {
        (true, None) => match services.as_slice() {
            [only] => request.service_name = Some((*only).to_string()),
            [] => {
                return Err(invalid(
                    "name the Compose service that listens on the port".to_string(),
                ))
            }
            _ => {
                return Err(invalid(format!(
                    "name the Compose service that listens on the port: {}",
                    services.join(", ")
                )))
            }
        },
        // Not deployed yet, so its services are not known: the deployment
        // refuses a name the file does not have.
        (true, Some(service)) if !services.is_empty() && !services.contains(&service.as_str()) => {
            return Err(invalid(format!(
                "its Compose file has no service '{service}'. Services: {}",
                services.join(", ")
            )))
        }
        (false, Some(service)) => {
            return Err(invalid(format!(
                "it runs a single container, so there is no service '{service}' to name"
            )))
        }
        (true, Some(_)) | (false, None) => {}
    }
    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_this_machine_lacks_is_only_believed_in_a_container() {
        // TEST-NET-3: no machine has it.
        let elsewhere = Ipv4Addr::new(203, 0, 113, 99);
        assert!(!believable(elsewhere, false));
        assert!(believable(elsewhere, true));
        assert!(believable(Ipv4Addr::LOCALHOST, false));
    }
}
