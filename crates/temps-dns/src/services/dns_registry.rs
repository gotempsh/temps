// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Internal DNS registry — authoritative store for `*.temps.local` records.
//!
//! See ADR-011. This service is the **only** writer to `service_endpoints`
//! and `node_dns_state`. Per-node Hickory resolvers consume it via the
//! sync HTTP endpoint (handlers/dns_sync.rs) — they never read the DB
//! directly.
//!
//! ## Generation semantics
//!
//! Every mutation bumps a cluster-wide monotonic counter. Agents long-poll
//! `WHERE generation > $applied_generation` and ACK back what they applied.
//! The counter is computed at write-time inside a transaction as
//! `MAX(generation) + 1`, with `FOR UPDATE` on the holding row to serialise
//! concurrent writers. This is intentional: we want a *strict* monotonic
//! sequence so the `since=N` long-poll diff is well-defined.
//!
//! ## Container restarts (the IP-churn problem)
//!
//! Docker assigns a fresh IP to a container on every `docker create` (and
//! after `rm` + `create`). The lifecycle hook therefore calls
//! [`replace_endpoints_for_owner`] on every container *start*, not just
//! first creation. That method does delete+insert atomically inside one
//! transaction so consumers never see a window with both old and new IPs
//! present. Old generation numbers are not reused — the new insert gets a
//! fresh, higher generation.
//!
//! ## Distinct from `DnsRecordService`
//!
//! `DnsRecordService` (in `record_service.rs`) manages DNS records at
//! **external providers** like Cloudflare and Route53 for user-facing
//! domains. `DnsRegistry` manages records in the **internal** zone served
//! by Temps' own per-node resolvers. They share zero code and serve
//! completely different traffic.

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, ConnectionTrait, DatabaseConnection,
    DatabaseTransaction, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Statement,
    TransactionTrait,
};
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::Arc;
use temps_core::DBDateTime;
use temps_entities::{dns_name_claims, dns_name_conflicts, node_dns_state, service_endpoints};
use thiserror::Error;
use tracing::{debug, info, warn};

/// Allowed DNS record types in the internal zone.
///
/// Matches the CHECK constraint on `service_endpoints.record_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordType {
    A,
    Aaaa,
    Srv,
    Cname,
}

impl RecordType {
    pub fn as_str(&self) -> &'static str {
        match self {
            RecordType::A => "A",
            RecordType::Aaaa => "AAAA",
            RecordType::Srv => "SRV",
            RecordType::Cname => "CNAME",
        }
    }
}

impl FromStr for RecordType {
    type Err = DnsRegistryError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "A" => Ok(RecordType::A),
            "AAAA" => Ok(RecordType::Aaaa),
            "SRV" => Ok(RecordType::Srv),
            "CNAME" => Ok(RecordType::Cname),
            other => Err(DnsRegistryError::Validation {
                message: format!("unknown record_type {:?}", other),
            }),
        }
    }
}

/// Allowed owner kinds. Matches the CHECK constraint on
/// `service_endpoints.owner_kind`. Determines how `owner_id` is interpreted
/// for GC and lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerKind {
    /// `owner_id` is `service_members.id` — Tier 2 records (per-container).
    ServiceMember,
    /// `owner_id` is `external_services.id` — Tier 3 records (role aliases
    /// like `primary.<svc>` and the `<svc>.temps.local` VIP).
    ServiceRole,
    /// `owner_id` is `nodes.id` — node identity records.
    Node,
    /// Opaque static configuration (cluster-wide constants, hand-edited).
    Static,
    /// Legacy: `owner_id` is `deployments.id`. Written by binaries older
    /// than ADR-055 phase 0, which owned an environment's stable name by its
    /// current deployment, a new owner on every redeploy. Still accepted for
    /// one release so a rolled-back binary can publish; nothing in this
    /// release writes it. See [`OwnerKind::Environment`].
    Deployment,
    /// `owner_id` is `environments.id` — the stable FQDN
    /// (`<env-slug>.<project-slug>.temps.local`) that the edge proxy
    /// resolves to a live container set. Owned by the environment, not by
    /// a deployment, so the name and its claim survive every redeploy
    /// (ADR-055 §10).
    Environment,
    /// `owner_id` is `environments.id` — the environment's subdomain alias
    /// (`<environment subdomain>.temps.local`, ADR-105 D7). The weakest claim
    /// in the zone: any other owner that publishes the same name takes it
    /// over, and the alias is refused (and reported) until the name is free.
    EnvironmentSubdomain,
}

impl OwnerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            OwnerKind::ServiceMember => "service_member",
            OwnerKind::ServiceRole => "service_role",
            OwnerKind::Node => "node",
            OwnerKind::Static => "static",
            OwnerKind::Deployment => "deployment",
            OwnerKind::Environment => "environment",
            OwnerKind::EnvironmentSubdomain => {
                temps_core::internal_access::ENVIRONMENT_ALIAS_OWNER_KIND
            }
        }
    }
}

impl FromStr for OwnerKind {
    type Err = DnsRegistryError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "service_member" => Ok(OwnerKind::ServiceMember),
            "service_role" => Ok(OwnerKind::ServiceRole),
            "node" => Ok(OwnerKind::Node),
            "static" => Ok(OwnerKind::Static),
            "deployment" => Ok(OwnerKind::Deployment),
            "environment" => Ok(OwnerKind::Environment),
            temps_core::internal_access::ENVIRONMENT_ALIAS_OWNER_KIND => {
                Ok(OwnerKind::EnvironmentSubdomain)
            }
            other => Err(DnsRegistryError::Validation {
                message: format!("unknown owner_kind {:?}", other),
            }),
        }
    }
}

/// Resolver health states. Mirrors `node_dns_state.health` CHECK.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolverHealth {
    Healthy,
    Degraded,
    Stale,
    Unknown,
}

impl ResolverHealth {
    pub fn as_str(&self) -> &'static str {
        match self {
            ResolverHealth::Healthy => "healthy",
            ResolverHealth::Degraded => "degraded",
            ResolverHealth::Stale => "stale",
            ResolverHealth::Unknown => "unknown",
        }
    }
}

/// One record to insert. `generation` is assigned by the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointDraft {
    pub fqdn: String,
    pub record_type: RecordType,
    /// Required for A/AAAA. For CNAME, the target hostname goes here.
    /// For SRV (which we don't write today but the schema supports), the
    /// resolved target IP.
    pub target_ip: Option<String>,
    pub target_port: Option<i32>,
    pub ttl: i32,
    pub owner_kind: OwnerKind,
    pub owner_id: i64,
    pub node_id: Option<i32>,
}

impl EndpointDraft {
    fn validate(&self) -> Result<(), DnsRegistryError> {
        if self.fqdn.trim().is_empty() {
            return Err(DnsRegistryError::Validation {
                message: "fqdn cannot be empty".into(),
            });
        }
        if self.fqdn.len() > 253 {
            return Err(DnsRegistryError::Validation {
                message: format!(
                    "fqdn {:?} exceeds 253 chars (RFC 1035)",
                    truncate(&self.fqdn, 80)
                ),
            });
        }
        if self.ttl <= 0 || self.ttl > 86_400 {
            return Err(DnsRegistryError::Validation {
                message: format!(
                    "ttl {} out of range (1..=86400) for fqdn {}",
                    self.ttl, self.fqdn
                ),
            });
        }
        match self.record_type {
            RecordType::A => {
                let ip = self
                    .target_ip
                    .as_deref()
                    .ok_or_else(|| DnsRegistryError::Validation {
                        message: format!("A record for {} requires target_ip", self.fqdn),
                    })?;
                let parsed = IpAddr::from_str(ip).map_err(|_| DnsRegistryError::InvalidIp {
                    fqdn: self.fqdn.clone(),
                    value: ip.to_string(),
                })?;
                if !parsed.is_ipv4() {
                    return Err(DnsRegistryError::Validation {
                        message: format!("A record for {} requires IPv4, got {}", self.fqdn, ip),
                    });
                }
            }
            RecordType::Aaaa => {
                let ip = self
                    .target_ip
                    .as_deref()
                    .ok_or_else(|| DnsRegistryError::Validation {
                        message: format!("AAAA record for {} requires target_ip", self.fqdn),
                    })?;
                let parsed = IpAddr::from_str(ip).map_err(|_| DnsRegistryError::InvalidIp {
                    fqdn: self.fqdn.clone(),
                    value: ip.to_string(),
                })?;
                if !parsed.is_ipv6() {
                    return Err(DnsRegistryError::Validation {
                        message: format!("AAAA record for {} requires IPv6, got {}", self.fqdn, ip),
                    });
                }
            }
            RecordType::Srv | RecordType::Cname => {
                if self.target_ip.as_deref().map(str::is_empty).unwrap_or(true) {
                    return Err(DnsRegistryError::Validation {
                        message: format!(
                            "{} record for {} requires non-empty target",
                            self.record_type.as_str(),
                            self.fqdn
                        ),
                    });
                }
            }
        }
        Ok(())
    }
}

/// What an agent receives in response to `GET .../dns/changes?since=N`.
#[derive(Debug, Clone)]
pub struct ChangeSet {
    /// The highest generation included in this response — the agent ACKs
    /// this back after applying.
    pub generation: i64,
    /// True when `since=0` or the diff is too large; client should replace
    /// its full zone instead of merging.
    pub full_snapshot: bool,
    /// Records to add (or, in snapshot mode, the entire zone).
    pub records: Vec<service_endpoints::Model>,
    /// Records the agent should remove from its zone. Empty in snapshot mode.
    pub removed_ids: Vec<i64>,
}

#[derive(Error, Debug)]
pub enum DnsRegistryError {
    #[error("DNS endpoint {endpoint_id} not found")]
    NotFound { endpoint_id: i64 },

    #[error("Node DNS state not found for node {node_id}")]
    NodeStateNotFound { node_id: i32 },

    #[error("Validation error: {message}")]
    Validation { message: String },

    #[error("Invalid IP literal {value:?} for {fqdn}")]
    InvalidIp { fqdn: String, value: String },

    /// A publish for a name another owner holds (ADR-055 §10). Nothing was
    /// written; the publisher's existing records are unchanged.
    #[error(
        "DNS name '{fqdn}' is held by {holder_kind} {holder_id}; {owner_kind} {owner_id} \
         cannot publish it. Its publish was refused and recorded as a name conflict \
         (see `temps doctor`); rename one of the two or remove the other to resolve it"
    )]
    NameClaimed {
        fqdn: String,
        owner_kind: String,
        owner_id: i64,
        holder_kind: String,
        holder_id: i64,
    },

    #[error("ACK rejected: node {node_id} tried to ACK generation {acked} but only {current} has been issued")]
    AckTooHigh {
        node_id: i32,
        acked: i64,
        current: i64,
    },

    /// More addresses are named on one host than a create's reservation
    /// list may carry. A partial list could leave out an address a record
    /// still names, so none is returned.
    #[error(
        "more than {limit} overlay addresses are named by DNS records or cluster members on \
         node {node_id:?}; the full set of reserved addresses could not be read"
    )]
    TooManyNamedAddresses { node_id: Option<i32>, limit: u64 },

    #[error("Database error: {0}")]
    Database(#[from] sea_orm::DbErr),
}

// Note: `#[from]` on the `Database` variant generates `From<sea_orm::DbErr>`.
// We deliberately do NOT map `RecordNotFound` to `NotFound` at this layer
// because `NotFound` requires an `endpoint_id`. Callers that have the ID
// in scope produce the typed `NotFound` themselves.

/// Snapshot returned by `get_full_zone`. Equivalent to a `since=0` ChangeSet
/// but distinguished at the type level so call sites can't accidentally
/// treat it as a diff.
#[derive(Debug, Clone)]
pub struct ZoneSnapshot {
    pub generation: i64,
    pub records: Vec<service_endpoints::Model>,
}

/// If the diff would include more records than this, we fall back to
/// returning a full snapshot instead. Picked to keep a single response
/// well under typical body limits while still letting agents catch up
/// from short outages without re-snapshotting.
/// TTL of a cluster member's own record (`<cluster>-<ordinal>.<cluster>`).
pub const CLUSTER_MEMBER_RECORD_TTL: i32 = 30;

/// The name a cluster member is published under: the monitor at ordinal 0.
pub fn cluster_member_fqdn(service_name: &str, ordinal: i32) -> String {
    format!("{service_name}-{ordinal}.{service_name}.temps.local")
}

/// What one [`DnsRegistry::follow_member_addresses`] call changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemberFollow {
    /// Members moved to the address their container holds now.
    pub moved: i64,
    /// Records moved with them.
    pub records_moved: i64,
    /// Records removed because their member's container is not running.
    pub withdrawn: u64,
    /// Records published again on the address their member holds.
    pub republished: i64,
}

/// The `(name, ip)` pairs a follow call observed, from `$2` and `$3`.
const OBSERVED: &str = "SELECT name, ip FROM jsonb_array_elements_text($2::jsonb) \
                        WITH ORDINALITY AS n(name, i) \
                        JOIN jsonb_array_elements_text($3::jsonb) \
                        WITH ORDINALITY AS a(ip, j) ON i = j";

/// Member statuses whose records the provisioning path still owns.
const PROVISIONING: &str = "('pending', 'creating')";

/// `members_seen`: every overlay member of host `$1`, whether its container
/// was reported running (`seen`), the address it holds (`seen_ip`, NULL when
/// it is not running or its address is not trusted), whether it has a
/// record, and whether every record of its matches `seen_ip`.
fn members_seen() -> String {
    format!(
        "members_seen AS ( \
         SELECT sm.id, sm.compute_ip, sm.status, sm.port, sm.ordinal, \
                es.name AS service_name, es.topology, o.ip AS seen_ip, \
                o.name IS NOT NULL AS seen, \
                EXISTS (SELECT 1 FROM service_endpoints se \
                        WHERE se.owner_kind = 'service_member' AND se.owner_id = sm.id) \
                  AS has_record, \
                EXISTS (SELECT 1 FROM service_endpoints se \
                        WHERE se.owner_kind = 'service_member' AND se.owner_id = sm.id \
                          AND se.target_ip IS DISTINCT FROM o.ip) AS stale_record \
         FROM service_members sm \
         LEFT JOIN external_services es ON es.id = sm.service_id \
         LEFT JOIN ({OBSERVED}) o ON o.name = sm.container_name \
         WHERE sm.node_id IS NOT DISTINCT FROM $1::int AND sm.compute_ip IS NOT NULL)"
    )
}

/// A running member of `members_seen` whose record should be published:
/// a settled cluster member with a port, and no record or a stale one.
const REPUBLISH: &str = "status = 'running' AND topology = 'cluster' AND port IS NOT NULL \
                         AND service_name IS NOT NULL AND (NOT has_record OR stale_record)";

#[derive(Clone)]
pub struct DnsRegistry {
    db: Arc<DatabaseConnection>,
}

impl DnsRegistry {
    pub fn new(db: Arc<DatabaseConnection>) -> Self {
        Self { db }
    }

    /// Insert or replace exactly the records belonging to one owner,
    /// atomically. **This is the lifecycle hook's primary entry point.**
    ///
    /// Behaviour:
    /// 1. Open a transaction and take the generation lock. When the publish
    ///    would change nothing (the owner already has exactly these
    ///    records and claims, and nothing is left to clean up), return the
    ///    current generation without writing: periodic republishes of an
    ///    unchanged zone never move the generation, so resolvers re-read
    ///    only on a real change. Otherwise bump the generation.
    /// 2. Claim every name in `drafts` (ADR-055 §10). A name another owner
    ///    holds refuses the whole publish with
    ///    [`DnsRegistryError::NameClaimed`]: the transaction rolls back, the
    ///    caller's existing records stay as they were, and the refusal is
    ///    recorded in `dns_name_conflicts`.
    /// 3. Release the owner's claims on names it no longer publishes.
    /// 4. Delete every existing row of the owner, and every leftover row of
    ///    another owner under a name the caller now holds (written by a
    ///    rolled-back binary or before claims existed), except rows of an
    ///    owner recorded as a conflict, which are reported, never removed.
    /// 5. Insert each new draft with the new generation, and commit.
    ///
    /// A container restart that produces a different IP becomes a
    /// delete-old + insert-new in one generation bump. Resolvers see
    /// the change as a single atomic update.
    pub async fn replace_endpoints_for_owner(
        &self,
        owner_kind: OwnerKind,
        owner_id: i64,
        drafts: &[EndpointDraft],
    ) -> Result<i64, DnsRegistryError> {
        replace_endpoints_on(self.db.as_ref(), owner_kind, owner_id, drafts).await
    }

    /// [`Self::replace_endpoints_for_owner`] inside the caller's transaction
    /// `txn`, as a savepoint: for a caller that holds a lock in `txn` while
    /// it publishes, so the publish needs no second pool connection (with
    /// one connection, it would wait for the caller's forever). Nothing is
    /// committed here: the caller's commit publishes the records. A refused
    /// name rolls the savepoint back and records the conflict in `txn`, so
    /// the caller commits that too.
    pub async fn replace_endpoints_for_owner_in(
        txn: &DatabaseTransaction,
        owner_kind: OwnerKind,
        owner_id: i64,
        drafts: &[EndpointDraft],
    ) -> Result<i64, DnsRegistryError> {
        replace_endpoints_on(txn, owner_kind, owner_id, drafts).await
    }

    /// Every recorded name conflict, oldest first. Read by `temps doctor`
    /// and the cluster DNS status endpoint.
    pub async fn list_name_conflicts(
        &self,
    ) -> Result<Vec<dns_name_conflicts::Model>, DnsRegistryError> {
        Ok(dns_name_conflicts::Entity::find()
            .order_by_asc(dns_name_conflicts::Column::FirstSeenAt)
            .order_by_asc(dns_name_conflicts::Column::Id)
            .all(self.db.as_ref())
            .await?)
    }

    /// The claim on one name, if any. `fqdn` is normalised first.
    pub async fn claim_for(
        &self,
        fqdn: &str,
    ) -> Result<Option<dns_name_claims::Model>, DnsRegistryError> {
        Ok(dns_name_claims::Entity::find_by_id(normalize_fqdn(fqdn))
            .one(self.db.as_ref())
            .await?)
    }

    /// Delete every record for an owner. Used by the container-stop hook
    /// and by the GC reconciler. No-op if no records exist (returns 0).
    pub async fn delete_by_owner(
        &self,
        owner_kind: OwnerKind,
        owner_id: i64,
    ) -> Result<u64, DnsRegistryError> {
        let txn = self.db.begin().await?;
        lock_generation(&txn).await?;
        let res = service_endpoints::Entity::delete_many()
            .filter(service_endpoints::Column::OwnerKind.eq(owner_kind.as_str()))
            .filter(service_endpoints::Column::OwnerId.eq(owner_id))
            .exec(&txn)
            .await?;
        // The owner is gone from the zone: its names are free for the next
        // publisher, and it is no longer in conflict with anyone.
        dns_name_claims::Entity::delete_many()
            .filter(dns_name_claims::Column::OwnerKind.eq(owner_kind.as_str()))
            .filter(dns_name_claims::Column::OwnerId.eq(owner_id))
            .exec(&txn)
            .await?;
        dns_name_conflicts::Entity::delete_many()
            .filter(dns_name_conflicts::Column::OwnerKind.eq(owner_kind.as_str()))
            .filter(dns_name_conflicts::Column::OwnerId.eq(owner_id))
            .exec(&txn)
            .await?;

        // Bump the generation iff something actually changed; otherwise
        // we'd churn the long-poll cursor for nothing.
        if res.rows_affected > 0 {
            let _ = next_generation(&txn).await?;
        }
        txn.commit().await?;
        Ok(res.rows_affected)
    }

    /// Delete every record that points at `node_id`, inside the caller's
    /// transaction. Called by node removal **before** it locks or deletes
    /// the `nodes` row, and must stay first: see [`lock_generation`] for the
    /// deadlock this ordering prevents.
    ///
    /// Deleting is also the right outcome on its own. These records advertise
    /// addresses on the node being removed, and the `ON DELETE SET NULL`
    /// cascade would otherwise keep them in the zone (with no generation
    /// bump, so resolvers never hear about it) until the next full publish.
    ///
    /// Bumps the generation iff a record was deleted. Nothing is committed
    /// here; a caller that rolls back keeps the records.
    /// Take the registry's generation lock in the caller's transaction
    /// `txn`, without bumping the generation: for a caller that will write
    /// endpoints in `txn` and must lock another row first. Every DNS writer
    /// takes this lock before an endpoint row or a `nodes` row (a node's
    /// removal does, in this order), so taking it first keeps the caller in
    /// that order.
    pub async fn lock_generation_in(txn: &DatabaseTransaction) -> Result<(), DnsRegistryError> {
        lock_generation(txn).await.map(|_| ())
    }

    pub async fn delete_node_endpoints_in(
        txn: &DatabaseTransaction,
        node_id: i32,
    ) -> Result<u64, DnsRegistryError> {
        lock_generation(txn).await?;
        let res = service_endpoints::Entity::delete_many()
            .filter(service_endpoints::Column::NodeId.eq(node_id))
            .exec(txn)
            .await?;
        if res.rows_affected > 0 {
            let generation = next_generation(txn).await?;
            debug!(
                node_id,
                deleted = res.rows_affected,
                new_generation = generation,
                "deleted DNS endpoints of a node being removed"
            );
        }
        Ok(res.rows_affected)
    }

    /// Every record currently published for one owner, newest generation
    /// first. Read-only companion to [`Self::replace_endpoints_for_owner`].
    ///
    /// Callers use this to answer "is this name actually resolvable?"
    /// *before* handing an address to a workload. Without it the only way
    /// to find out an FQDN was never published is a connection timeout
    /// inside the user's container, which is exactly the silent failure
    /// this method exists to prevent.
    pub async fn list_by_owner(
        &self,
        owner_kind: OwnerKind,
        owner_id: i64,
    ) -> Result<Vec<service_endpoints::Model>, DnsRegistryError> {
        service_endpoints::Entity::find()
            .filter(service_endpoints::Column::OwnerKind.eq(owner_kind.as_str()))
            .filter(service_endpoints::Column::OwnerId.eq(owner_id))
            .order_by_desc(service_endpoints::Column::Generation)
            .all(self.db.as_ref())
            .await
            .map_err(DnsRegistryError::Database)
    }

    /// Every record currently published for the owners `owner_ids` of one
    /// kind, in a single query: the batch form of [`Self::list_by_owner`]
    /// for a caller that checks many owners at once (a heartbeat's
    /// services). Empty without a query when `owner_ids` is.
    pub async fn list_by_owners(
        &self,
        owner_kind: OwnerKind,
        owner_ids: &[i64],
    ) -> Result<Vec<service_endpoints::Model>, DnsRegistryError> {
        if owner_ids.is_empty() {
            return Ok(Vec::new());
        }
        service_endpoints::Entity::find()
            .filter(service_endpoints::Column::OwnerKind.eq(owner_kind.as_str()))
            .filter(service_endpoints::Column::OwnerId.is_in(owner_ids.iter().copied()))
            .order_by_desc(service_endpoints::Column::Generation)
            .all(self.db.as_ref())
            .await
            .map_err(DnsRegistryError::Database)
    }

    /// Most addresses [`Self::addresses_named_on_host`] returns.
    pub const MAX_NAMED_ADDRESSES: u64 = 4096;

    /// Every IPv4 address an A record or a cluster member on host `node_id`
    /// (`None`: the control plane) still names, except the records of
    /// `except` (an owner kind and id). A container given one of these would
    /// receive the traffic of a record that names it, so a new service
    /// container on that host is never attached on one. Bounded by
    /// [`Self::MAX_NAMED_ADDRESSES`].
    pub async fn addresses_named_on_host(
        &self,
        node_id: Option<i32>,
        except: (OwnerKind, i64),
    ) -> Result<Vec<std::net::Ipv4Addr>, DnsRegistryError> {
        self.addresses_named_on_host_within(node_id, except, Self::MAX_NAMED_ADDRESSES)
            .await
    }

    /// [`Self::addresses_named_on_host`] with `limit` in place of
    /// [`Self::MAX_NAMED_ADDRESSES`]: one row more is read, and finding it
    /// is [`DnsRegistryError::TooManyNamedAddresses`].
    async fn addresses_named_on_host_within(
        &self,
        node_id: Option<i32>,
        except: (OwnerKind, i64),
        limit: u64,
    ) -> Result<Vec<std::net::Ipv4Addr>, DnsRegistryError> {
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT ip FROM ( \
                     SELECT se.target_ip AS ip FROM service_endpoints se \
                     WHERE se.node_id IS NOT DISTINCT FROM $1::int \
                       AND se.record_type = 'A' AND se.target_ip IS NOT NULL \
                       AND NOT (se.owner_kind = $2 AND se.owner_id = $3) \
                     UNION \
                     SELECT sm.compute_ip AS ip FROM service_members sm \
                     WHERE sm.node_id IS NOT DISTINCT FROM $1::int \
                       AND sm.compute_ip IS NOT NULL \
                       AND NOT ($2 = 'service_member' AND sm.id::bigint = $3) \
                       AND NOT ($2 = 'service_role' AND sm.service_id::bigint = $3) \
                 ) named ORDER BY ip LIMIT $4",
                vec![
                    node_id.into(),
                    except.0.as_str().into(),
                    except.1.into(),
                    i64::try_from(limit.saturating_add(1))
                        .unwrap_or(i64::MAX)
                        .into(),
                ],
            ))
            .await?;
        if rows.len() as u64 > limit {
            return Err(DnsRegistryError::TooManyNamedAddresses { node_id, limit });
        }
        let mut addresses = Vec::with_capacity(rows.len());
        for row in rows {
            let ip: String = row.try_get("", "ip")?;
            if let Ok(address) = ip.trim().parse::<std::net::Ipv4Addr>() {
                addresses.push(address);
            }
        }
        Ok(addresses)
    }

    /// Hourly janitor: delete `service_endpoints` rows whose owner has
    /// vanished from `service_members` (Tier 2 GC), `external_services`
    /// (Tier 3 GC) or `environments`, and the claims and conflicts of
    /// vanished owners. Returns the number of orphan records deleted.
    ///
    /// Catches edge cases the live lifecycle hooks miss:
    /// - A `delete_service` whose `delete_by_owner` call failed mid-flight
    ///   (control-plane crash between DB tx commit and DNS cleanup).
    /// - Manual DB surgery that removes members without going through the
    ///   manager.
    /// - Records left over from earlier code revisions.
    ///
    /// One transaction wraps the deletion + generation bump, so resolvers
    /// observe orphan removal as a single atomic update.
    pub async fn gc_orphan_records(&self) -> Result<u64, DnsRegistryError> {
        let txn = self.db.begin().await?;
        lock_generation(&txn).await?;

        // Tier 2: orphan service_member records. NOT EXISTS is faster than
        // a LEFT JOIN here because owner_id is BIGINT and service_members.id
        // is INT — the planner uses the PK index either way, but NOT EXISTS
        // lets it short-circuit on the first match.
        let tier2 = txn
            .execute(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "DELETE FROM service_endpoints \
                 WHERE owner_kind = 'service_member' \
                 AND NOT EXISTS ( \
                     SELECT 1 FROM service_members WHERE id = service_endpoints.owner_id \
                 )"
                .to_string(),
            ))
            .await?;

        // Tier 3: orphan service_role records (owner_id is external_services.id).
        let tier3 = txn
            .execute(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "DELETE FROM service_endpoints \
                 WHERE owner_kind = 'service_role' \
                 AND NOT EXISTS ( \
                     SELECT 1 FROM external_services WHERE id = service_endpoints.owner_id \
                 )"
                .to_string(),
            ))
            .await?;

        // Environment records (ADR-055 §10) and subdomain aliases (ADR-105
        // D7) whose environment was deleted.
        let environments = txn
            .execute(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "DELETE FROM service_endpoints \
                 WHERE owner_kind IN ('environment', 'environment_subdomain') \
                 AND NOT EXISTS ( \
                     SELECT 1 FROM environments \
                     WHERE id = service_endpoints.owner_id AND deleted_at IS NULL \
                 )"
                .to_string(),
            ))
            .await?;

        // Claims and conflicts of owners that are gone: a vanished holder's
        // names become free, and a vanished loser stops being reported.
        for table_owner in [
            ("dns_name_claims", "owner_kind", "owner_id"),
            ("dns_name_conflicts", "owner_kind", "owner_id"),
            ("dns_name_conflicts", "holder_kind", "holder_id"),
        ] {
            let (table, kind, id) = table_owner;
            txn.execute(Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "DELETE FROM {table} t WHERE \
                     (t.{kind} = 'service_member' AND NOT EXISTS \
                         (SELECT 1 FROM service_members WHERE id = t.{id})) \
                     OR (t.{kind} = 'service_role' AND NOT EXISTS \
                         (SELECT 1 FROM external_services WHERE id = t.{id})) \
                     OR (t.{kind} IN ('environment', 'environment_subdomain') AND NOT EXISTS \
                         (SELECT 1 FROM environments WHERE id = t.{id} AND deleted_at IS NULL))"
                ),
            ))
            .await?;
        }

        let total = tier2.rows_affected() + tier3.rows_affected() + environments.rows_affected();
        if total > 0 {
            let _ = next_generation(&txn).await?;
        }
        txn.commit().await?;
        Ok(total)
    }

    /// Drift-detection query: list nodes whose resolver hasn't ACK'd any
    /// generation in the last `stale_after_seconds` seconds. Used by the
    /// janitor to log warnings (and eventually surface in the ops UI).
    ///
    /// Returns `(node_id, applied_generation, server_generation)` tuples.
    /// `node_id` is from `node_dns_state`; `server_generation` is the
    /// current cluster-wide generation. The gap between the two is how
    /// far behind the resolver is.
    pub async fn list_stale_resolvers(
        &self,
        stale_after_seconds: i64,
    ) -> Result<Vec<StaleResolver>, DnsRegistryError> {
        if stale_after_seconds <= 0 {
            return Err(DnsRegistryError::Validation {
                message: format!("stale_after_seconds must be positive, got {stale_after_seconds}"),
            });
        }
        let current = current_generation(self.db.as_ref()).await?;
        let rows = self
            .db
            .as_ref()
            .query_all(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT node_id, applied_generation \
                 FROM node_dns_state \
                 WHERE last_sync_at IS NULL \
                    OR last_sync_at < (now() - ($1::bigint || ' seconds')::interval) \
                 ORDER BY node_id",
                [stale_after_seconds.into()],
            ))
            .await?;

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let node_id: i32 = row
                .try_get("", "node_id")
                .map_err(DnsRegistryError::Database)?;
            let applied: i64 = row
                .try_get("", "applied_generation")
                .map_err(DnsRegistryError::Database)?;
            out.push(StaleResolver {
                node_id,
                applied_generation: applied,
                server_generation: current,
            });
        }
        Ok(out)
    }

    /// Keep the per-member records of one host's cluster members true to
    /// what its containers hold now.
    ///
    /// `node_id` is the host: a worker, or `None` for the control plane
    /// (whose members have no node and which sends no heartbeat). `observed`
    /// is every running container on that host's overlay with the address it
    /// holds (container name → address). Members that never had an overlay
    /// address are left alone: their records were never built from one.
    ///
    /// 1. **Move**: a member whose container now holds another address than
    ///    its recorded `compute_ip` is moved to it, together with its own
    ///    record and its cluster's role records that named the old address.
    ///    Only records owned by the member or its cluster move: an address
    ///    Docker handed to another workload stays that workload's.
    /// 2. **Withdraw**: a member whose container is not running on the
    ///    overlay has its record removed. Docker hands a stopped container's
    ///    address to whichever container starts next, so the record could
    ///    otherwise send the member's traffic to another workload, possibly
    ///    another project's. The member keeps its name claim, so nobody else
    ///    can take the name meanwhile.
    /// 3. **Republish**: a running member whose record is missing or names
    ///    another address than the one its container holds gets its record
    ///    back on that address.
    ///
    /// Moves and withdrawals commit together in one generation bump;
    /// republishing goes through [`Self::replace_endpoints_for_owner`]. Most
    /// calls change nothing and cost one read. An empty `observed` changes
    /// nothing: it is what an agent that could not list its containers
    /// would send.
    pub async fn follow_member_addresses(
        &self,
        node_id: Option<i32>,
        observed: &[(String, IpAddr)],
    ) -> Result<MemberFollow, DnsRegistryError> {
        self.follow_member_addresses_with_unverified(node_id, observed, &[])
            .await
    }

    /// [`Self::follow_member_addresses`] of a report some of whose
    /// containers were seen running but with an address the caller does not
    /// trust (outside the host's overlay subnet). Those `unverified`
    /// containers are running, so their members' records are not withdrawn,
    /// but their address is never followed: they are neither moved nor
    /// republished, and keep the records they have. With no trusted address
    /// in `observed` nothing changes, as for an empty report.
    pub async fn follow_member_addresses_with_unverified(
        &self,
        node_id: Option<i32>,
        observed: &[(String, IpAddr)],
        unverified: &[String],
    ) -> Result<MemberFollow, DnsRegistryError> {
        if observed.is_empty() {
            return Ok(MemberFollow::default());
        }
        // An unverified container is observed with no address (a JSON null,
        // so `o.ip` is NULL): present for the withdrawal, never a move.
        let names: Vec<String> = observed
            .iter()
            .map(|(name, _)| name.clone())
            .chain(unverified.iter().cloned())
            .collect();
        let ips: Vec<serde_json::Value> = observed
            .iter()
            .map(|(_, ip)| serde_json::Value::from(ip.to_string()))
            .chain(unverified.iter().map(|_| serde_json::Value::Null))
            .collect();
        let names = serde_json::Value::from(names);
        let ips = serde_json::Value::Array(ips);
        let observed_params = || -> Vec<sea_orm::Value> {
            vec![node_id.into(), names.clone().into(), ips.clone().into()]
        };

        // Most calls change nothing: find out before taking the lock.
        let pending = self
            .db
            .query_one(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "WITH {} \
                     SELECT count(*) FILTER (WHERE seen_ip IS NOT NULL \
                                               AND seen_ip <> compute_ip) AS drifted, \
                            count(*) FILTER (WHERE NOT seen AND has_record \
                                               AND status NOT IN {PROVISIONING}) AS absent, \
                            count(*) FILTER (WHERE seen_ip IS NOT NULL AND {REPUBLISH}) \
                              AS unpublished \
                     FROM members_seen",
                    members_seen()
                ),
                observed_params(),
            ))
            .await?;
        let count = |column: &str| -> Result<i64, DnsRegistryError> {
            Ok(match &pending {
                Some(row) => row.try_get::<i64>("", column)?,
                None => 0,
            })
        };
        let (drifted, absent, unpublished) =
            (count("drifted")?, count("absent")?, count("unpublished")?);
        if drifted == 0 && absent == 0 && unpublished == 0 {
            return Ok(MemberFollow::default());
        }

        let mut outcome = MemberFollow::default();
        if drifted > 0 || absent > 0 {
            let txn = self.db.begin().await?;
            // Lock order: the generation row before any endpoint row.
            let generation = next_generation(&txn).await?;
            let mut params = observed_params();
            params.push(generation.into());
            let moved = txn
                .query_one(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    format!(
                        "WITH moved AS ( \
                             SELECT sm.id, sm.service_id, sm.compute_ip AS old_ip, \
                                    o.ip AS new_ip \
                             FROM service_members sm \
                             JOIN ({OBSERVED}) o ON o.name = sm.container_name \
                             WHERE sm.node_id IS NOT DISTINCT FROM $1::int \
                               AND sm.compute_ip IS NOT NULL AND sm.compute_ip <> o.ip \
                             FOR UPDATE OF sm), \
                         members AS ( \
                             UPDATE service_members s \
                             SET compute_ip = m.new_ip, updated_at = now() \
                             FROM moved m WHERE s.id = m.id RETURNING s.id), \
                         records AS ( \
                             UPDATE service_endpoints se \
                             SET target_ip = m.new_ip, generation = $4, updated_at = now() \
                             FROM moved m \
                             WHERE se.record_type IN ('A', 'AAAA') \
                               AND se.target_ip = m.old_ip \
                               AND ((se.owner_kind = 'service_member' AND se.owner_id = m.id) \
                                 OR (se.owner_kind = 'service_role' \
                                     AND se.owner_id = m.service_id)) \
                             RETURNING se.id) \
                         SELECT (SELECT count(*) FROM members) AS members, \
                                (SELECT count(*) FROM records) AS records"
                    ),
                    params,
                ))
                .await?;
            if let Some(row) = moved {
                outcome.moved = row.try_get::<i64>("", "members")?;
                outcome.records_moved = row.try_get::<i64>("", "records")?;
            }
            outcome.withdrawn = txn
                .execute(Statement::from_sql_and_values(
                    sea_orm::DatabaseBackend::Postgres,
                    format!(
                        "DELETE FROM service_endpoints se \
                         USING service_members sm \
                         LEFT JOIN ({OBSERVED}) o ON o.name = sm.container_name \
                         WHERE se.owner_kind = 'service_member' AND se.owner_id = sm.id \
                           AND sm.node_id IS NOT DISTINCT FROM $1::int \
                           AND sm.compute_ip IS NOT NULL AND o.name IS NULL \
                           AND sm.status NOT IN {PROVISIONING}"
                    ),
                    observed_params(),
                ))
                .await?
                .rows_affected();
            txn.commit().await?;
            if outcome.withdrawn > 0 {
                warn!(
                    node_id,
                    withdrawn = outcome.withdrawn,
                    generation,
                    "cluster members are not running on the overlay; withdrew their DNS \
                     records so their addresses cannot send traffic to another container"
                );
            }
            if outcome.moved > 0 {
                info!(
                    node_id,
                    members = outcome.moved,
                    records = outcome.records_moved,
                    generation,
                    "service containers changed overlay address; moved their records"
                );
            }
        }

        if unpublished > 0 {
            outcome.republished = self
                .republish_member_records(node_id, observed_params())
                .await?;
        }
        Ok(outcome)
    }

    /// Step 3 of [`Self::follow_member_addresses`]: publish the record of
    /// every running member of `node_id` whose record is missing or names
    /// another address than its container holds. One publish per member;
    /// a refused name is logged and the others still go ahead.
    async fn republish_member_records(
        &self,
        node_id: Option<i32>,
        params: Vec<sea_orm::Value>,
    ) -> Result<i64, DnsRegistryError> {
        let rows = self
            .db
            .query_all(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "WITH {} \
                     SELECT id, service_name, ordinal, port, seen_ip FROM members_seen \
                     WHERE seen_ip IS NOT NULL AND {REPUBLISH} ORDER BY id",
                    members_seen()
                ),
                params,
            ))
            .await?;
        let mut republished = 0;
        for row in rows {
            let member_id: i32 = row.try_get("", "id")?;
            let service_name: String = row.try_get("", "service_name")?;
            let ordinal: i32 = row.try_get("", "ordinal")?;
            let port: i32 = row.try_get("", "port")?;
            let ip: String = row.try_get("", "seen_ip")?;
            let fqdn = cluster_member_fqdn(&service_name, ordinal);
            let record_type = match IpAddr::from_str(&ip) {
                Ok(IpAddr::V6(_)) => RecordType::Aaaa,
                _ => RecordType::A,
            };
            let draft = EndpointDraft {
                fqdn: fqdn.clone(),
                record_type,
                target_ip: Some(ip.clone()),
                target_port: Some(port),
                ttl: CLUSTER_MEMBER_RECORD_TTL,
                owner_kind: OwnerKind::ServiceMember,
                owner_id: i64::from(member_id),
                node_id,
            };
            match self
                .replace_endpoints_for_owner(
                    OwnerKind::ServiceMember,
                    i64::from(member_id),
                    &[draft],
                )
                .await
            {
                Ok(_) => {
                    republished += 1;
                    info!(
                        node_id,
                        member_id,
                        fqdn = %fqdn,
                        ip = %ip,
                        "republished a cluster member's DNS record on the address its \
                         container holds"
                    );
                }
                Err(error) => warn!(
                    node_id,
                    member_id,
                    fqdn = %fqdn,
                    ip = %ip,
                    %error,
                    "could not republish a cluster member's DNS record"
                ),
            }
        }
        Ok(republished)
    }

    /// Return DNS changes since `since`.
    ///
    /// A changed generation is currently returned as an authoritative full
    /// snapshot. Endpoint replacement is implemented as delete-old +
    /// insert-new, and deleted rows leave no tombstone behind. Sending only
    /// the new rows would therefore make workers retain the old row IDs and
    /// eventually serve stale or duplicate answers. Full snapshots preserve
    /// correctness until the registry has durable deletion tombstones.
    pub async fn get_changes_since(&self, since: i64) -> Result<ChangeSet, DnsRegistryError> {
        let current = current_generation(self.db.as_ref()).await?;
        if since <= 0 || current <= since {
            // since=0 → snapshot. current<=since → no change (snapshot=false,
            // empty records, generation=current).
            if since <= 0 {
                let snap = self.get_full_zone().await?;
                return Ok(ChangeSet {
                    generation: snap.generation,
                    full_snapshot: true,
                    records: snap.records,
                    removed_ids: vec![],
                });
            }
            return Ok(ChangeSet {
                generation: current,
                full_snapshot: false,
                records: vec![],
                removed_ids: vec![],
            });
        }

        let snap = self.get_full_zone().await?;
        Ok(ChangeSet {
            generation: snap.generation,
            full_snapshot: true,
            records: snap.records,
            removed_ids: vec![],
        })
    }

    /// Return the entire zone plus the current generation. Used when an
    /// agent first connects, recovers from a long outage, or after a
    /// reconciliation that detected drift.
    pub async fn get_full_zone(&self) -> Result<ZoneSnapshot, DnsRegistryError> {
        let generation = current_generation(self.db.as_ref()).await?;
        let records = service_endpoints::Entity::find()
            .order_by_asc(service_endpoints::Column::Fqdn)
            .order_by_asc(service_endpoints::Column::RecordType)
            .order_by_asc(service_endpoints::Column::Id)
            .all(self.db.as_ref())
            .await?;
        Ok(ZoneSnapshot {
            generation,
            records,
        })
    }

    /// Agent ACK after applying a generation. Idempotent: if `applied` is
    /// less than the stored value, the row stays as-is (no rollback) and
    /// `last_sync_at` is still bumped so we know the agent is alive.
    /// `applied > current_generation()` is rejected — that would mean the
    /// agent claims state we never produced.
    pub async fn ack_applied(
        &self,
        node_id: i32,
        applied: i64,
    ) -> Result<node_dns_state::Model, DnsRegistryError> {
        let current = current_generation(self.db.as_ref()).await?;
        if applied > current {
            return Err(DnsRegistryError::AckTooHigh {
                node_id,
                acked: applied,
                current,
            });
        }

        let txn = self.db.begin().await?;
        let existing = node_dns_state::Entity::find_by_id(node_id)
            .one(&txn)
            .await?;
        let now = chrono::Utc::now();

        let model = match existing {
            Some(row) => {
                let new_applied = std::cmp::max(row.applied_generation, applied);
                let mut am: node_dns_state::ActiveModel = row.into();
                am.applied_generation = Set(new_applied);
                am.last_sync_at = Set(Some(now));
                am.health = Set(ResolverHealth::Healthy.as_str().to_string());
                am.update(&txn).await?
            }
            None => {
                let am = node_dns_state::ActiveModel {
                    node_id: Set(node_id),
                    applied_generation: Set(applied),
                    last_sync_at: Set(Some(now)),
                    health: Set(ResolverHealth::Healthy.as_str().to_string()),
                };
                am.insert(&txn).await?
            }
        };
        txn.commit().await?;
        Ok(model)
    }

    /// Read-only: applied state for a node. Used by ops dashboards and the
    /// drift detector.
    pub async fn get_node_state(
        &self,
        node_id: i32,
    ) -> Result<Option<node_dns_state::Model>, DnsRegistryError> {
        let row = node_dns_state::Entity::find_by_id(node_id)
            .one(self.db.as_ref())
            .await?;
        Ok(row)
    }

    /// Worker nodes whose heartbeat is stale, sorted, counted from
    /// `watching_since` ([`temps_core::node_liveness::stale_heartbeat_cutoff`]):
    /// the workers an environment's name falls back to only when no other
    /// worker has it ([`super::deployment_publisher::scope_internal_names`]).
    /// One indexed read of the small `nodes` table.
    pub async fn silent_worker_ids(
        &self,
        watching_since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<i32>, DnsRegistryError> {
        use sea_orm::{Condition, QuerySelect};
        use temps_entities::nodes;
        let Some(cutoff) =
            temps_core::node_liveness::stale_heartbeat_cutoff(watching_since, chrono::Utc::now())
        else {
            return Ok(Vec::new());
        };
        let mut ids: Vec<i32> = nodes::Entity::find()
            .select_only()
            .column(nodes::Column::Id)
            .filter(
                Condition::any()
                    .add(nodes::Column::LastHeartbeat.is_null())
                    .add(nodes::Column::LastHeartbeat.lt(cutoff)),
            )
            .into_tuple()
            .all(self.db.as_ref())
            .await?;
        ids.sort_unstable();
        Ok(ids)
    }

    /// Advance the generation without changing a record, so every resolver
    /// fetches the zone again and scopes it anew: for a change that is not
    /// stored in the zone, such as a worker going silent or coming back.
    pub async fn bump_generation(&self) -> Result<i64, DnsRegistryError> {
        let txn = self.db.begin().await?;
        let generation = next_generation(&txn).await?;
        txn.commit().await?;
        Ok(generation)
    }

    /// Total number of records currently in the `*.temps.local` zone, across
    /// every owner and node. Used by the cluster DNS status endpoint
    /// (`GET /api/cluster/dns/status`) to give an operator a cluster-wide
    /// number alongside each node's per-resolver `record_count`.
    pub async fn total_record_count(&self) -> Result<i64, DnsRegistryError> {
        let count = service_endpoints::Entity::find()
            .count(self.db.as_ref())
            .await?;
        // `count()` returns u64; the zone is bounded by cluster size and
        // container count, nowhere near i64::MAX, but saturate rather than
        // wrap on the (impossible in practice) overflow case.
        Ok(i64::try_from(count).unwrap_or(i64::MAX))
    }
}

/// Drift-detector row returned by [`DnsRegistry::list_stale_resolvers`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleResolver {
    pub node_id: i32,
    pub applied_generation: i64,
    pub server_generation: i64,
}

impl StaleResolver {
    /// How many generations behind the cluster this node is.
    pub fn lag(&self) -> i64 {
        self.server_generation - self.applied_generation
    }
}

/// The body of [`DnsRegistry::replace_endpoints_for_owner`] on `conn`: its
/// own transaction on a pool, a savepoint inside a caller's transaction.
async fn replace_endpoints_on<C: ConnectionTrait + TransactionTrait>(
    conn: &C,
    owner_kind: OwnerKind,
    owner_id: i64,
    drafts: &[EndpointDraft],
) -> Result<i64, DnsRegistryError> {
    for d in drafts {
        d.validate()?;
        if d.owner_kind != owner_kind || d.owner_id != owner_id {
            return Err(DnsRegistryError::Validation {
                message: format!(
                    "draft owner ({}, {}) does not match call args ({}, {})",
                    d.owner_kind.as_str(),
                    d.owner_id,
                    owner_kind.as_str(),
                    owner_id
                ),
            });
        }
    }
    let mut names: Vec<String> = drafts.iter().map(|d| normalize_fqdn(&d.fqdn)).collect();
    names.sort();
    names.dedup();

    let txn = conn.begin().await?;
    // Lock first (lock order, see `lock_generation`), then skip the
    // whole write when it would change nothing: publishers re-run on
    // every route reload and periodic reconcile, and every bump makes
    // every node's resolver fetch a full snapshot.
    let current = lock_generation(&txn).await?;
    if publish_is_unchanged(&txn, owner_kind, owner_id, &names, drafts).await? {
        txn.commit().await?;
        debug!(
            owner_kind = owner_kind.as_str(),
            owner_id,
            generation = current,
            count = drafts.len(),
            "DNS endpoints unchanged; generation not bumped"
        );
        return Ok(current);
    }
    let generation = next_generation(&txn).await?;

    if let Some(refusal) = claim_names(&txn, owner_kind, owner_id, &names).await? {
        txn.rollback().await?;
        record_conflict(conn, &refusal).await;
        return Err(refusal.into_error());
    }

    // The publish holds every name it writes, so whatever this owner was
    // refused before is over, and names it stopped publishing are free.
    let names_json = serde_json::Value::from(names.clone());
    txn.execute(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Postgres,
        "DELETE FROM dns_name_claims WHERE owner_kind = $1 AND owner_id = $2 \
         AND fqdn NOT IN (SELECT jsonb_array_elements_text($3::jsonb))",
        [
            owner_kind.as_str().into(),
            owner_id.into(),
            names_json.clone().into(),
        ],
    ))
    .await?;
    dns_name_conflicts::Entity::delete_many()
        .filter(dns_name_conflicts::Column::OwnerKind.eq(owner_kind.as_str()))
        .filter(dns_name_conflicts::Column::OwnerId.eq(owner_id))
        .exec(&txn)
        .await?;

    let deleted = service_endpoints::Entity::delete_many()
        .filter(service_endpoints::Column::OwnerKind.eq(owner_kind.as_str()))
        .filter(service_endpoints::Column::OwnerId.eq(owner_id))
        .exec(&txn)
        .await?;
    let leftovers = txn
        .execute(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "DELETE FROM service_endpoints se \
             WHERE lower(rtrim(se.fqdn, '.')) IN (SELECT jsonb_array_elements_text($1::jsonb)) \
             AND NOT EXISTS ( \
                 SELECT 1 FROM dns_name_conflicts c \
                 WHERE c.fqdn = lower(rtrim(se.fqdn, '.')) \
                   AND c.owner_kind = se.owner_kind AND c.owner_id = se.owner_id \
             )",
            [names_json.into()],
        ))
        .await?
        .rows_affected();
    debug!(
        owner_kind = owner_kind.as_str(),
        owner_id,
        deleted = deleted.rows_affected,
        leftovers_replaced = leftovers,
        new_generation = generation,
        new_records = drafts.len(),
        "replacing DNS endpoints for owner"
    );

    for d in drafts {
        let now = chrono::Utc::now();
        let am = service_endpoints::ActiveModel {
            fqdn: Set(d.fqdn.clone()),
            record_type: Set(d.record_type.as_str().to_string()),
            target_ip: Set(d.target_ip.clone()),
            target_port: Set(d.target_port),
            ttl: Set(d.ttl),
            owner_kind: Set(d.owner_kind.as_str().to_string()),
            owner_id: Set(d.owner_id),
            node_id: Set(d.node_id),
            generation: Set(generation),
            created_at: Set(now),
            updated_at: Set(now),
            ..Default::default()
        };
        // The caller holds this name, so a row still colliding on
        // (fqdn, record_type, target_ip) belongs to a recorded conflict
        // owner and gives the same answer. Taking it over keeps the
        // answer and the publish atomic; it can never move a name to an
        // owner that does not hold it, because the claim was checked above.
        service_endpoints::Entity::insert(am)
            .on_conflict(
                sea_orm::sea_query::OnConflict::columns([
                    service_endpoints::Column::Fqdn,
                    service_endpoints::Column::RecordType,
                    service_endpoints::Column::TargetIp,
                ])
                .update_columns([
                    service_endpoints::Column::TargetPort,
                    service_endpoints::Column::Ttl,
                    service_endpoints::Column::OwnerKind,
                    service_endpoints::Column::OwnerId,
                    service_endpoints::Column::NodeId,
                    service_endpoints::Column::Generation,
                    service_endpoints::Column::UpdatedAt,
                ])
                .to_owned(),
            )
            .exec(&txn)
            .await?;
    }

    txn.commit().await?;
    info!(
        owner_kind = owner_kind.as_str(),
        owner_id,
        generation,
        count = drafts.len(),
        "DNS endpoints replaced"
    );
    Ok(generation)
}

/// Record a refused publish in `dns_name_conflicts`. Logged at `warn`
/// the first time a conflict is seen and at `debug` afterwards, so a
/// publisher that retries on every route reload does not flood the log.
/// Best effort: the refusal is returned to the caller either way.
async fn record_conflict<C: ConnectionTrait>(conn: &C, refusal: &ClaimRefusal) {
    let result = conn
        .query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "INSERT INTO dns_name_conflicts \
                 (fqdn, owner_kind, owner_id, holder_kind, holder_id, first_seen_at, last_seen_at) \
             VALUES ($1, $2, $3, $4, $5, now(), now()) \
             ON CONFLICT (fqdn, owner_kind, owner_id) DO UPDATE \
             SET holder_kind = EXCLUDED.holder_kind, holder_id = EXCLUDED.holder_id, \
                 last_seen_at = now() \
             RETURNING (xmax = 0) AS inserted",
            [
                refusal.fqdn.clone().into(),
                refusal.owner_kind.as_str().into(),
                refusal.owner_id.into(),
                refusal.holder_kind.clone().into(),
                refusal.holder_id.into(),
            ],
        ))
        .await;
    match result {
        Ok(Some(row)) if row.try_get::<bool>("", "inserted").unwrap_or(false) => {
            warn!(
                fqdn = %refusal.fqdn,
                owner_kind = refusal.owner_kind.as_str(),
                owner_id = refusal.owner_id,
                holder_kind = %refusal.holder_kind,
                holder_id = refusal.holder_id,
                "internal DNS name conflict: publish refused because another owner holds the name"
            );
        }
        Ok(_) => {
            debug!(
                fqdn = %refusal.fqdn,
                owner_kind = refusal.owner_kind.as_str(),
                owner_id = refusal.owner_id,
                "internal DNS name conflict seen again; publish refused"
            );
        }
        Err(e) => {
            warn!(
                fqdn = %refusal.fqdn,
                owner_kind = refusal.owner_kind.as_str(),
                owner_id = refusal.owner_id,
                error = %e,
                "failed to record internal DNS name conflict"
            );
        }
    }
}

/// Bump the cluster-wide monotonic generation counter and return the new
/// value. Atomic via `UPDATE ... RETURNING` against the `dns_generation`
/// singleton row. Concurrent writers serialise on Postgres' row lock, which
/// must be taken before any endpoint row is touched (see [`lock_generation`]).
///
/// The counter lives in its own table (not derived from
/// `MAX(service_endpoints.generation)`) so that:
///
/// - deleting all rows from `service_endpoints` does NOT reset the counter
///   (which would break the long-poll "since=N" invariant for any agent
///   that already saw a higher value);
/// - the counter survives full table rebuilds, restores, and migrations.
///
/// Sequence-style allocators (e.g. Postgres SEQUENCE) would hand out gaps
/// on rolled-back transactions; for our long-poll diff cursor, gap-free
/// monotonicity is much easier to reason about.
async fn next_generation(txn: &DatabaseTransaction) -> Result<i64, DnsRegistryError> {
    let row = txn
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "UPDATE dns_generation SET current = current + 1, updated_at = now() \
             WHERE id = 1 RETURNING current"
                .to_string(),
        ))
        .await?
        .ok_or_else(|| DnsRegistryError::Validation {
            message: "dns_generation singleton row missing — migration not applied?".into(),
        })?;
    let g: i64 = row
        .try_get("", "current")
        .map_err(DnsRegistryError::Database)?;
    Ok(g)
}

/// Take the `dns_generation` row lock without bumping the counter.
///
/// **Lock order.** Every transaction that writes `service_endpoints` takes
/// this lock *before* touching any endpoint row. A writer that locks endpoint
/// rows first and the generation second can deadlock against one that does
/// the opposite. The same applies to a `nodes` delete: its `ON DELETE SET
/// NULL` cascade locks endpoint rows while a concurrent publish already holds
/// some of them and waits on the node row through the `node_id` foreign key.
/// With this lock taken first, those writers queue behind each other instead.
///
/// Used by writers that only bump the generation when something actually
/// changed; [`next_generation`] takes the same lock and bumps unconditionally.
async fn lock_generation(txn: &DatabaseTransaction) -> Result<i64, DnsRegistryError> {
    let row = txn
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT current FROM dns_generation WHERE id = 1 FOR UPDATE".to_string(),
        ))
        .await?
        .ok_or_else(|| DnsRegistryError::Validation {
            message: "dns_generation singleton row missing — migration not applied?".into(),
        })?;
    row.try_get("", "current")
        .map_err(DnsRegistryError::Database)
}

/// What a publish leaves in `service_endpoints` for one owner, keyed like
/// the table's unique index `(fqdn, record_type, target_ip)`, with
/// `(target_port, ttl, node_id)` as the value. A later draft with the same
/// key replaces an earlier one, as the publish's upsert does.
type EndpointSet =
    std::collections::BTreeMap<(String, String, Option<String>), (Option<i32>, i32, Option<i32>)>;

fn desired_endpoints(drafts: &[EndpointDraft]) -> EndpointSet {
    drafts
        .iter()
        .map(|d| {
            (
                (
                    d.fqdn.clone(),
                    d.record_type.as_str().to_string(),
                    d.target_ip.clone(),
                ),
                (d.target_port, d.ttl, d.node_id),
            )
        })
        .collect()
}

/// Whether publishing `drafts` for this owner would leave the registry
/// exactly as it is, so the publish can skip its writes and the generation
/// bump. Called with the generation lock held. True only when all hold:
///
/// - the owner's rows are exactly the drafts (same names, types, targets,
///   ports, TTLs and nodes);
/// - the owner holds a claim on exactly the drafts' names, and nobody else
///   holds one of them;
/// - no refusal of this owner is recorded (a publish clears them);
/// - no other owner has a row under one of the names, other than an owner
///   recorded as a conflict (a publish removes those leftovers).
///
/// Anything else, and the publish runs in full.
async fn publish_is_unchanged(
    txn: &DatabaseTransaction,
    owner_kind: OwnerKind,
    owner_id: i64,
    names: &[String],
    drafts: &[EndpointDraft],
) -> Result<bool, DnsRegistryError> {
    let existing: EndpointSet = service_endpoints::Entity::find()
        .filter(service_endpoints::Column::OwnerKind.eq(owner_kind.as_str()))
        .filter(service_endpoints::Column::OwnerId.eq(owner_id))
        .all(txn)
        .await?
        .into_iter()
        .map(|row| {
            (
                (row.fqdn, row.record_type, row.target_ip),
                (row.target_port, row.ttl, row.node_id),
            )
        })
        .collect();
    if existing != desired_endpoints(drafts) {
        return Ok(false);
    }

    let claims = dns_name_claims::Entity::find()
        .filter(
            sea_orm::Condition::any()
                .add(
                    sea_orm::Condition::all()
                        .add(dns_name_claims::Column::OwnerKind.eq(owner_kind.as_str()))
                        .add(dns_name_claims::Column::OwnerId.eq(owner_id)),
                )
                .add(dns_name_claims::Column::Fqdn.is_in(names.iter().cloned())),
        )
        .all(txn)
        .await?;
    let held_exactly_the_names = claims.len() == names.len()
        && claims.iter().all(|claim| {
            claim.owner_kind == owner_kind.as_str()
                && claim.owner_id == owner_id
                && names.binary_search(&claim.fqdn).is_ok()
        });
    if !held_exactly_the_names {
        return Ok(false);
    }

    let names_json = serde_json::Value::from(names.to_vec());
    let pending = txn
        .query_one(Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT \
                 EXISTS (SELECT 1 FROM dns_name_conflicts \
                         WHERE owner_kind = $1 AND owner_id = $2) \
              OR EXISTS (SELECT 1 FROM service_endpoints se \
                         WHERE lower(rtrim(se.fqdn, '.')) IN \
                               (SELECT jsonb_array_elements_text($3::jsonb)) \
                           AND NOT (se.owner_kind = $1 AND se.owner_id = $2) \
                           AND NOT EXISTS ( \
                               SELECT 1 FROM dns_name_conflicts c \
                               WHERE c.fqdn = lower(rtrim(se.fqdn, '.')) \
                                 AND c.owner_kind = se.owner_kind \
                                 AND c.owner_id = se.owner_id)) \
             AS pending",
            [
                owner_kind.as_str().into(),
                owner_id.into(),
                names_json.into(),
            ],
        ))
        .await?
        .ok_or_else(|| DnsRegistryError::Validation {
            message: format!(
                "checking pending DNS changes for owner ({}, {owner_id}) returned no row",
                owner_kind.as_str()
            ),
        })?;
    let pending: bool = pending
        .try_get("", "pending")
        .map_err(DnsRegistryError::Database)?;
    Ok(!pending)
}

async fn current_generation<C: ConnectionTrait>(db: &C) -> Result<i64, DnsRegistryError> {
    let row = db
        .query_one(Statement::from_string(
            sea_orm::DatabaseBackend::Postgres,
            "SELECT current FROM dns_generation WHERE id = 1".to_string(),
        ))
        .await?
        .ok_or_else(|| DnsRegistryError::Validation {
            message: "dns_generation singleton row missing — migration not applied?".into(),
        })?;
    let g: i64 = row
        .try_get("", "current")
        .map_err(DnsRegistryError::Database)?;
    Ok(g)
}

/// Normalise an internal DNS name for ownership: lower case, no trailing
/// dot. DNS names are case-insensitive, so `Foo.temps.local` and
/// `foo.temps.local.` are one name and can have only one owner. Must match
/// `lower(rtrim(fqdn, '.'))` in the claims migration and queries.
pub fn normalize_fqdn(fqdn: &str) -> String {
    fqdn.trim().trim_end_matches('.').to_ascii_lowercase()
}

/// A publish refused because another owner holds one of its names.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaimRefusal {
    fqdn: String,
    owner_kind: OwnerKind,
    owner_id: i64,
    holder_kind: String,
    holder_id: i64,
}

impl ClaimRefusal {
    fn into_error(self) -> DnsRegistryError {
        DnsRegistryError::NameClaimed {
            fqdn: self.fqdn,
            owner_kind: self.owner_kind.as_str().to_string(),
            owner_id: self.owner_id,
            holder_kind: self.holder_kind,
            holder_id: self.holder_id,
        }
    }
}

/// Claim `names` for the owner inside `txn`: insert the free ones, then read
/// every claim back. Returns the first name held by someone else, in name
/// order, so a refusal is reproducible. Two statements whatever the number
/// of names.
async fn claim_names(
    txn: &DatabaseTransaction,
    owner_kind: OwnerKind,
    owner_id: i64,
    names: &[String],
) -> Result<Option<ClaimRefusal>, DnsRegistryError> {
    if names.is_empty() {
        return Ok(None);
    }
    // An environment's subdomain alias yields to every other owner (ADR-105
    // D7): a managed service, node or static name publishing the same name
    // takes its claim. The alias's records under the name are then leftovers
    // of an owner without the claim, which the publish removes, and its next
    // publish is refused and reported as a conflict.
    if owner_kind != OwnerKind::EnvironmentSubdomain {
        dns_name_claims::Entity::delete_many()
            .filter(dns_name_claims::Column::Fqdn.is_in(names.iter().cloned()))
            .filter(dns_name_claims::Column::OwnerKind.eq(OwnerKind::EnvironmentSubdomain.as_str()))
            .exec(txn)
            .await?;
    }
    let now = chrono::Utc::now();
    let rows = names.iter().map(|fqdn| dns_name_claims::ActiveModel {
        fqdn: Set(fqdn.clone()),
        owner_kind: Set(owner_kind.as_str().to_string()),
        owner_id: Set(owner_id),
        target_workload_id: Set(None),
        created_at: Set(now),
        updated_at: Set(now),
    });
    dns_name_claims::Entity::insert_many(rows)
        .on_conflict(
            sea_orm::sea_query::OnConflict::column(dns_name_claims::Column::Fqdn)
                .do_nothing()
                .to_owned(),
        )
        .do_nothing()
        .exec(txn)
        .await?;
    let claims = dns_name_claims::Entity::find()
        .filter(dns_name_claims::Column::Fqdn.is_in(names.iter().cloned()))
        .order_by_asc(dns_name_claims::Column::Fqdn)
        .all(txn)
        .await?;
    Ok(claims
        .into_iter()
        .find(|claim| claim.owner_kind != owner_kind.as_str() || claim.owner_id != owner_id)
        .map(|claim| ClaimRefusal {
            fqdn: claim.fqdn,
            owner_kind,
            owner_id,
            holder_kind: claim.owner_kind,
            holder_id: claim.owner_id,
        }))
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", &s[..n])
    }
}

// Compile-time check that the `DBDateTime` import is exercised — keeps the
// `use` statement honest if we ever stop touching the column directly.
const _: fn() -> Option<DBDateTime> = || None;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn named_rows(ips: &[&str]) -> Vec<std::collections::BTreeMap<String, sea_orm::Value>> {
        ips.iter()
            .map(|ip| std::collections::BTreeMap::from([("ip".to_string(), (*ip).into())]))
            .collect()
    }

    /// A reservation list cut at the limit could leave out an address a
    /// record still names: one row past it is an error, not a short list.
    #[tokio::test]
    async fn more_named_addresses_than_the_limit_is_an_error_not_a_partial_list() {
        let db = Arc::new(
            sea_orm::MockDatabase::new(sea_orm::DatabaseBackend::Postgres)
                .append_query_results([named_rows(&["10.0.0.1", "10.0.0.2", "10.0.0.3"])])
                .append_query_results([named_rows(&["10.0.0.1", "10.0.0.2"])])
                .into_connection(),
        );
        let registry = DnsRegistry::new(db);
        let error = registry
            .addresses_named_on_host_within(Some(4), (OwnerKind::ServiceRole, 7), 2)
            .await
            .expect_err("three addresses do not fit in two");
        assert!(
            matches!(
                error,
                DnsRegistryError::TooManyNamedAddresses {
                    node_id: Some(4),
                    limit: 2
                }
            ),
            "{error}"
        );
        let within = registry
            .addresses_named_on_host_within(Some(4), (OwnerKind::ServiceRole, 7), 2)
            .await
            .expect("two addresses fit");
        assert_eq!(within.len(), 2);
    }

    #[test]
    fn record_type_round_trip() {
        for s in ["A", "AAAA", "SRV", "CNAME"] {
            assert_eq!(RecordType::from_str(s).unwrap().as_str(), s);
        }
        assert!(RecordType::from_str("TXT").is_err());
    }

    #[test]
    fn owner_kind_round_trip() {
        for s in [
            "service_member",
            "service_role",
            "node",
            "static",
            "deployment",
            "environment",
            "environment_subdomain",
        ] {
            assert_eq!(OwnerKind::from_str(s).unwrap().as_str(), s);
        }
        assert!(OwnerKind::from_str("hammer").is_err());
    }

    #[test]
    fn normalize_fqdn_folds_case_and_trailing_dot() {
        assert_eq!(
            normalize_fqdn("Primary.Foo.temps.local."),
            "primary.foo.temps.local"
        );
        assert_eq!(normalize_fqdn(" a.temps.local "), "a.temps.local");
        assert_eq!(normalize_fqdn("a.temps.local"), "a.temps.local");
    }

    #[test]
    fn name_claimed_error_names_both_owners() {
        let refusal = ClaimRefusal {
            fqdn: "primary.foo.temps.local".into(),
            owner_kind: OwnerKind::Environment,
            owner_id: 12,
            holder_kind: "service_role".into(),
            holder_id: 4,
        };
        let message = refusal.into_error().to_string();
        assert!(message.contains("'primary.foo.temps.local'"), "{message}");
        assert!(message.contains("held by service_role 4"), "{message}");
        assert!(
            message.contains("environment 12 cannot publish it"),
            "{message}"
        );
    }

    #[test]
    fn validates_a_record_requires_ipv4() {
        let bad = EndpointDraft {
            fqdn: "x.temps.local".into(),
            record_type: RecordType::A,
            target_ip: Some("fd00::1".into()),
            target_port: None,
            ttl: 30,
            owner_kind: OwnerKind::Static,
            owner_id: 1,
            node_id: None,
        };
        let err = bad.validate().unwrap_err();
        assert!(
            matches!(err, DnsRegistryError::Validation { .. }),
            "expected Validation error, got {err:?}"
        );

        let ok = EndpointDraft {
            target_ip: Some("172.20.5.10".into()),
            ..bad
        };
        ok.validate().unwrap();
    }

    #[test]
    fn validates_aaaa_record_requires_ipv6() {
        let bad = EndpointDraft {
            fqdn: "y.temps.local".into(),
            record_type: RecordType::Aaaa,
            target_ip: Some("172.20.5.10".into()),
            target_port: None,
            ttl: 30,
            owner_kind: OwnerKind::Static,
            owner_id: 1,
            node_id: None,
        };
        assert!(matches!(
            bad.validate().unwrap_err(),
            DnsRegistryError::Validation { .. }
        ));
    }

    #[test]
    fn validates_invalid_ip_literal() {
        let bad = EndpointDraft {
            fqdn: "z.temps.local".into(),
            record_type: RecordType::A,
            target_ip: Some("not.an.ip".into()),
            target_port: None,
            ttl: 30,
            owner_kind: OwnerKind::Static,
            owner_id: 1,
            node_id: None,
        };
        assert!(matches!(
            bad.validate().unwrap_err(),
            DnsRegistryError::InvalidIp { .. }
        ));
    }

    #[test]
    fn validates_ttl_range() {
        let mut d = EndpointDraft {
            fqdn: "t.temps.local".into(),
            record_type: RecordType::A,
            target_ip: Some("1.2.3.4".into()),
            target_port: None,
            ttl: 0,
            owner_kind: OwnerKind::Static,
            owner_id: 1,
            node_id: None,
        };
        assert!(matches!(
            d.validate().unwrap_err(),
            DnsRegistryError::Validation { .. }
        ));
        d.ttl = 100_000;
        assert!(matches!(
            d.validate().unwrap_err(),
            DnsRegistryError::Validation { .. }
        ));
        d.ttl = 30;
        d.validate().unwrap();
    }

    #[test]
    fn stale_resolver_lag_is_signed_difference() {
        let r = StaleResolver {
            node_id: 1,
            applied_generation: 5,
            server_generation: 12,
        };
        assert_eq!(r.lag(), 7);

        // If a resolver somehow ACK'd ahead of the server (only possible
        // mid-rollback), lag goes negative — surface it as-is rather than
        // clamp, so ops can see something weird is happening.
        let r2 = StaleResolver {
            node_id: 1,
            applied_generation: 10,
            server_generation: 8,
        };
        assert_eq!(r2.lag(), -2);
    }

    #[test]
    fn validates_empty_fqdn() {
        let bad = EndpointDraft {
            fqdn: "".into(),
            record_type: RecordType::A,
            target_ip: Some("1.2.3.4".into()),
            target_port: None,
            ttl: 30,
            owner_kind: OwnerKind::Static,
            owner_id: 1,
            node_id: None,
        };
        assert!(matches!(
            bad.validate().unwrap_err(),
            DnsRegistryError::Validation { .. }
        ));
    }

    fn env_draft(owner_id: i64, fqdn: &str, ip: &str) -> EndpointDraft {
        EndpointDraft {
            fqdn: fqdn.into(),
            record_type: RecordType::A,
            target_ip: Some(ip.into()),
            target_port: Some(80),
            ttl: 10,
            owner_kind: OwnerKind::Environment,
            owner_id,
            // node_id left NULL to avoid the FK to `nodes`; ownership is
            // decided by name, independent of node_id.
            node_id: None,
        }
    }

    async fn rows_named(db: &DatabaseConnection, fqdn: &str) -> Vec<service_endpoints::Model> {
        service_endpoints::Entity::find()
            .filter(service_endpoints::Column::Fqdn.eq(fqdn))
            .order_by_asc(service_endpoints::Column::Id)
            .all(db)
            .await
            .expect("query endpoints")
    }

    #[tokio::test]
    async fn test_redeploy_republishes_the_same_name_without_refusal() {
        // A redeploy re-publishes the same (fqdn, record_type, target_ip):
        // every deployment of an environment points at the same node bridge
        // IPs. Before the upsert this aborted the publish and stalled DNS on
        // dead container IPs; with per-deployment owners the second
        // deployment had to take the first one's row over. The environment
        // now owns the name (ADR-055 §10), so a redeploy is the same owner
        // publishing again: it must succeed and keep one row. Nothing
        // changed, so the generation stays where it was (resolvers re-read
        // the zone only on a real change).
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());
        let fqdn = "production.echo.temps.local";

        let g1 = registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                41,
                &[env_draft(41, fqdn, "172.20.0.1")],
            )
            .await
            .expect("first publish should succeed");
        // The redeploy: same environment, same bridge IP.
        let g2 = registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                41,
                &[env_draft(41, fqdn, "172.20.0.1")],
            )
            .await
            .expect("a redeploy must publish its name again without a refusal");

        assert_eq!(
            g2, g1,
            "an unchanged republish does not bump the generation"
        );
        let rows = rows_named(db.as_ref(), fqdn).await;
        assert_eq!(rows.len(), 1, "one row per (fqdn, type, ip)");
        assert_eq!(rows[0].owner_kind, "environment");
        assert_eq!(rows[0].owner_id, 41);
        assert_eq!(rows[0].generation, g1, "the row is the one first published");
        let claim = registry
            .claim_for(fqdn)
            .await
            .unwrap()
            .expect("name is claimed");
        assert_eq!(
            (claim.owner_kind.as_str(), claim.owner_id),
            ("environment", 41)
        );
    }

    /// ADR-105 D7: an environment's subdomain alias is the weakest claim.
    /// A managed service named like it takes the name over whichever came
    /// first; the alias is then refused and reported, and the environment's
    /// own two-label name is never touched by any of it.
    #[tokio::test]
    async fn test_a_managed_service_wins_a_name_over_an_environment_alias() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());
        let alias = |env: i64, fqdn: &str| EndpointDraft {
            owner_kind: OwnerKind::EnvironmentSubdomain,
            owner_id: env,
            ..env_draft(env, fqdn, "172.20.0.1")
        };
        let service = |id: i64, fqdn: &str| EndpointDraft {
            owner_kind: OwnerKind::ServiceRole,
            owner_id: id,
            ..env_draft(0, fqdn, "10.0.0.9")
        };
        let owners = |rows: Vec<service_endpoints::Model>| -> Vec<(String, i64)> {
            rows.into_iter()
                .map(|r| (r.owner_kind, r.owner_id))
                .collect()
        };

        // The environment's own name and its alias, published separately.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                7,
                &[env_draft(7, "production.orders.temps.local", "172.20.0.1")],
            )
            .await
            .unwrap();

        // 1. The alias came first; a service named like it is created later.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                7,
                &[alias(7, "orders-db.temps.local")],
            )
            .await
            .unwrap();
        registry
            .replace_endpoints_for_owner(
                OwnerKind::ServiceRole,
                3,
                &[service(3, "orders-db.temps.local")],
            )
            .await
            .expect("a service takes the name from an alias");
        assert_eq!(
            owners(rows_named(db.as_ref(), "orders-db.temps.local").await),
            [("service_role".to_string(), 3)],
            "the alias's record is gone with its claim"
        );
        let refused = registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                7,
                &[alias(7, "orders-db.temps.local")],
            )
            .await
            .unwrap_err();
        assert!(
            matches!(refused, DnsRegistryError::NameClaimed { .. }),
            "{refused}"
        );

        // 2. The service held the name first: the alias is refused outright.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::ServiceRole,
                4,
                &[service(4, "billing-db.temps.local")],
            )
            .await
            .unwrap();
        assert!(registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                8,
                &[alias(8, "billing-db.temps.local")],
            )
            .await
            .is_err());
        assert_eq!(
            owners(rows_named(db.as_ref(), "billing-db.temps.local").await),
            [("service_role".to_string(), 4)]
        );

        // Both losers are reported; the two-label name kept its owner.
        let conflicts = registry.list_name_conflicts().await.unwrap();
        for (fqdn, env) in [("orders-db.temps.local", 7), ("billing-db.temps.local", 8)] {
            assert!(
                conflicts.iter().any(|c| c.fqdn == fqdn
                    && c.owner_kind == "environment_subdomain"
                    && c.owner_id == env),
                "{fqdn}: {conflicts:?}"
            );
        }
        assert_eq!(
            owners(rows_named(db.as_ref(), "production.orders.temps.local").await),
            [("environment".to_string(), 7)]
        );

        // An alias never takes a name from another alias's environment
        // either: first come, first served among aliases.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                9,
                &[alias(9, "shop-production.temps.local")],
            )
            .await
            .unwrap();
        assert!(registry
            .replace_endpoints_for_owner(
                OwnerKind::EnvironmentSubdomain,
                10,
                &[alias(10, "shop-production.temps.local")],
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_cross_owner_publish_is_refused_and_recorded() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());
        let fqdn = "primary.foo.temps.local";

        // A clustered database `foo` holds its primary name.
        let role = EndpointDraft {
            owner_kind: OwnerKind::ServiceRole,
            owner_id: 4,
            ..env_draft(0, fqdn, "10.0.0.9")
        };
        registry
            .replace_endpoints_for_owner(OwnerKind::ServiceRole, 4, &[role])
            .await
            .unwrap();
        let before = registry.get_full_zone().await.unwrap();

        // An environment `primary` of project `foo` tries the same name, with
        // the same address (the old upsert would have taken the row over)
        // and with another one (it would have merged the answers).
        for ip in ["10.0.0.9", "172.20.0.1"] {
            let err = registry
                .replace_endpoints_for_owner(
                    OwnerKind::Environment,
                    12,
                    &[env_draft(12, "Primary.foo.temps.local.", ip)],
                )
                .await
                .unwrap_err();
            match &err {
                DnsRegistryError::NameClaimed {
                    fqdn: name,
                    owner_kind,
                    owner_id,
                    holder_kind,
                    holder_id,
                } => {
                    assert_eq!(name, fqdn, "the name is normalised");
                    assert_eq!((owner_kind.as_str(), *owner_id), ("environment", 12));
                    assert_eq!((holder_kind.as_str(), *holder_id), ("service_role", 4));
                }
                other => panic!("expected NameClaimed, got {other:?}"),
            }
            let message = err.to_string();
            assert!(
                message.contains("service_role 4") && message.contains("environment 12"),
                "{message}"
            );
        }

        let after = registry.get_full_zone().await.unwrap();
        assert_eq!(
            after.records, before.records,
            "a refused publish writes nothing"
        );
        assert_eq!(
            after.generation, before.generation,
            "nor bumps the generation"
        );

        let conflicts = registry.list_name_conflicts().await.unwrap();
        assert_eq!(conflicts.len(), 1, "repeats update one conflict row");
        assert_eq!(conflicts[0].fqdn, fqdn);
        assert_eq!(
            (conflicts[0].owner_kind.as_str(), conflicts[0].owner_id),
            ("environment", 12)
        );
        assert_eq!(
            (conflicts[0].holder_kind.as_str(), conflicts[0].holder_id),
            ("service_role", 4)
        );
        assert!(conflicts[0].last_seen_at >= conflicts[0].first_seen_at);

        // The holder goes away: the name is free, and the environment's next
        // publish claims it and clears its conflict.
        registry
            .delete_by_owner(OwnerKind::ServiceRole, 4)
            .await
            .unwrap();
        assert!(
            registry.claim_for(fqdn).await.unwrap().is_none(),
            "deleting releases the claim"
        );
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                12,
                &[env_draft(12, fqdn, "172.20.0.1")],
            )
            .await
            .expect("a released name can be claimed");
        assert!(registry.list_name_conflicts().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_publish_releases_names_it_stops_using() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());

        // An environment renamed from `staging` to `preview`.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                5,
                &[env_draft(5, "staging.shop.temps.local", "172.20.0.1")],
            )
            .await
            .unwrap();
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                5,
                &[env_draft(5, "preview.shop.temps.local", "172.20.0.1")],
            )
            .await
            .unwrap();
        assert!(registry
            .claim_for("staging.shop.temps.local")
            .await
            .unwrap()
            .is_none());
        assert!(rows_named(db.as_ref(), "staging.shop.temps.local")
            .await
            .is_empty());

        // Another environment can now take the old name.
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                6,
                &[env_draft(6, "staging.shop.temps.local", "172.20.0.1")],
            )
            .await
            .expect("the released name is free");
    }

    #[tokio::test]
    async fn test_holder_replaces_leftover_rows_from_a_rolled_back_binary() {
        // A binary older than the claims publishes as `deployment` and
        // ignores claims. After upgrading again, the environment, which
        // holds the name, must not be stuck behind those rows.
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());
        let fqdn = "production.shop.temps.local";
        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                9,
                &[env_draft(9, fqdn, "172.20.0.1")],
            )
            .await
            .unwrap();
        // What the old binary writes: same name, its own owner, same IP and
        // a second node's IP.
        for ip in ["172.20.0.1", "172.20.1.1"] {
            db.execute(Statement::from_sql_and_values(
                sea_orm::DatabaseBackend::Postgres,
                "INSERT INTO service_endpoints (fqdn, record_type, target_ip, target_port, ttl, \
                 owner_kind, owner_id, generation) VALUES ($1, 'A', $2, 80, 10, 'deployment', 77, 1) \
                 ON CONFLICT (fqdn, record_type, target_ip) DO UPDATE SET owner_kind = 'deployment', owner_id = 77",
                [fqdn.into(), ip.into()],
            ))
            .await
            .unwrap();
        }

        registry
            .replace_endpoints_for_owner(
                OwnerKind::Environment,
                9,
                &[
                    env_draft(9, fqdn, "172.20.0.1"),
                    env_draft(9, fqdn, "172.20.2.1"),
                ],
            )
            .await
            .expect("the holder republishes over leftovers");
        let rows = rows_named(db.as_ref(), fqdn).await;
        let mut got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.owner_kind.clone(),
                    r.owner_id,
                    r.target_ip.clone().unwrap_or_default(),
                )
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("environment".to_string(), 9, "172.20.0.1".to_string()),
                ("environment".to_string(), 9, "172.20.2.1".to_string()),
            ],
            "leftovers under a held name are replaced, not merged"
        );
    }

    #[tokio::test]
    async fn test_total_record_count() {
        let test_db = match temps_test_utils::TestDatabase::with_migrations().await {
            Ok(db) => db,
            Err(_) => {
                println!("Docker/DB not available, skipping test");
                return;
            }
        };
        let db = test_db.connection_arc();
        let registry = DnsRegistry::new(db.clone());

        assert_eq!(
            registry.total_record_count().await.unwrap(),
            0,
            "a fresh zone has no records"
        );

        registry
            .replace_endpoints_for_owner(
                OwnerKind::Deployment,
                300,
                &[
                    EndpointDraft {
                        fqdn: "count-a.echo.temps.local".into(),
                        record_type: RecordType::A,
                        target_ip: Some("172.20.0.10".into()),
                        target_port: Some(80),
                        ttl: 10,
                        owner_kind: OwnerKind::Deployment,
                        owner_id: 300,
                        node_id: None,
                    },
                    EndpointDraft {
                        fqdn: "count-b.echo.temps.local".into(),
                        record_type: RecordType::A,
                        target_ip: Some("172.20.0.11".into()),
                        target_port: Some(80),
                        ttl: 10,
                        owner_kind: OwnerKind::Deployment,
                        owner_id: 300,
                        node_id: None,
                    },
                ],
            )
            .await
            .expect("publish should succeed");

        assert_eq!(
            registry.total_record_count().await.unwrap(),
            2,
            "count reflects every record across owners"
        );

        registry
            .delete_by_owner(OwnerKind::Deployment, 300)
            .await
            .expect("delete should succeed");

        assert_eq!(
            registry.total_record_count().await.unwrap(),
            0,
            "count drops back to zero once records are removed"
        );
    }
}
