// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Service and cluster health: probes, snapshots and health history.

use super::crud::project_accessible_services;
use crate::externalsvc::{HealthProbeStatus, ServiceType};
use crate::services::*;
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, Select};
use temps_entities::{external_service_health_checks, external_services};
use tracing::{info, warn};

/// Format a `tokio_postgres::Error` (or any `std::error::Error`) by
/// walking its `source()` chain. `tokio_postgres::Error::Display` only
/// emits a brief tag like `db error` and hides the actual cause —
/// callers are expected to walk the chain themselves. This helper does
/// it so probe error messages surface the *real* failure (pg_hba miss,
/// auth failure, TLS rejection, etc.) instead of the useless tag.
/// Member statuses Temps records for a data member whose container is not
/// running: stopped by an operator or a cluster Stop, exited on its own (the
/// member watch), or failed to provision.
const DOWN_MEMBER_STATUSES: [&str; 3] = ["stopped", "exited", "failed"];

/// How long after its row was created a running data member may go
/// unlisted by the monitor and still count as joining. `pg_autoctl create`
/// registers within the first minute of its container starting, before it
/// copies any data, so a member unlisted past this was dropped from the
/// monitor or never joined: it is not being set up.
pub(crate) const MEMBER_JOIN_WINDOW_SECS: i64 = 30 * 60;

/// Whether running data member `member` is missing from the monitor's
/// `rows` (read successfully) past [`MEMBER_JOIN_WINDOW_SECS`] (F-ha-18).
/// Its row says `running`, yet no monitor row carries its name: a member
/// dropped from the monitor whose node came back (its keeper cannot find
/// its node id), or one that never registered. Either way it cannot take
/// over, and waiting does not fix it.
fn unregistered_past_join_window(
    member: &ServiceMemberInfo,
    rows: &[MonitorRow<'_>],
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    let legacy = format!("node-{}", member.ordinal);
    member.status == "running"
        && (now - member.created_at).num_seconds() >= MEMBER_JOIN_WINDOW_SECS
        && !rows
            .iter()
            .any(|row| row.name == member.container_name || row.name == legacy)
}

/// The data members of a cluster that are down, for the protection
/// verdict: a standby that is down is not "being set up".
/// A member the node failover marked lost (`unreachable`, see
/// `mark_services_on_lost_node`) is down and lost, unless the monitor
/// `rows` vouch for it (see [`member_lost_with_its_node`]). A running
/// member the monitor does not list past its join window is down too
/// ([`unregistered_past_join_window`]).
fn down_data_members(
    members: &[ServiceMemberInfo],
    rows: &[MonitorRow<'_>],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<DownDataMember> {
    members
        .iter()
        .filter(|m| is_role_data_member(&m.role))
        .filter_map(|m| {
            let lost = member_lost_with_its_node(m, rows);
            if m.status == MEMBER_STATUS_UNREACHABLE && !lost {
                // Its worker's agent stopped reporting, but the monitor
                // hears its PostgreSQL serving: not down.
                return None;
            }
            // A member the monitor lists but has not heard from in a minute
            // while failing its checks is lost too, so it counts once among
            // the roster's members (not as one still joining).
            let lost = lost || monitor_silent(m, rows);
            let unregistered = !lost && unregistered_past_join_window(m, rows, now);
            (lost || unregistered || DOWN_MEMBER_STATUSES.contains(&m.status.as_str())).then(|| {
                DownDataMember {
                    container_name: m.container_name.clone(),
                    provisioning_failed: !lost && m.status == "failed",
                    lost,
                    unregistered,
                    ordinal: m.ordinal,
                }
            })
        })
        .collect()
}

/// One monitor row as the verdicts need it: the name the member registered
/// under, its health (1 good, 0 failing, -1 not checked) and the seconds
/// since its keeper last reported.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MonitorRow<'a> {
    pub name: &'a str,
    pub health: i32,
    pub seconds_since_report: i64,
}

/// Whether data member `member` is lost with its node, by the one rule
/// shared with the sweep, removal admission and the member list
/// ([`lost_with_its_node`]): the node failover marked it `unreachable`, or
/// the sweep force-dropped it from the monitor (`monitor_dropped_at`,
/// F-ha-18: whatever its row's status says since), and no fresh, healthy
/// monitor row among `rows` vouches for it. A worker whose agent stopped
/// reporting while its PostgreSQL keeps serving does not make its member
/// lost.
///
/// [`lost_with_its_node`]: crate::services::cluster_state::lost_with_its_node
fn member_lost_with_its_node(member: &ServiceMemberInfo, rows: &[MonitorRow<'_>]) -> bool {
    let legacy = format!("node-{}", member.ordinal);
    let vouched = rows.iter().any(|row| {
        (row.name == member.container_name || row.name == legacy)
            && crate::services::cluster_state::monitor_vouches(row.health, row.seconds_since_report)
    });
    crate::services::cluster_state::lost_with_its_node(
        member.status == MEMBER_STATUS_UNREACHABLE || member.monitor_dropped_at.is_some(),
        vouched,
    )
}

/// Whether the monitor lists `member` (under its container name or legacy
/// `node-N` name) and has not heard from it for
/// [`MEMBER_SILENT_AFTER_SECS`](super::lost_members::MEMBER_SILENT_AFTER_SECS)
/// while its checks fail: the rule `monitor_lost_member` applies to rows.
fn monitor_silent(member: &ServiceMemberInfo, rows: &[MonitorRow<'_>]) -> bool {
    let legacy = format!("node-{}", member.ordinal);
    rows.iter().any(|row| {
        (row.name == member.container_name || row.name == legacy)
            && row.health == 0
            && row.seconds_since_report >= super::lost_members::MEMBER_SILENT_AFTER_SECS
    })
}

/// How long after a member's drop was recorded the monitor's word that it
/// serves overrides the record: past any drop still running, so the member
/// it vouches for was never dropped. The sweep stops waiting for a drop
/// after [`MONITOR_DROP_TIMEOUT`](super::lost_members::MONITOR_DROP_TIMEOUT),
/// but the command itself may still run: on a remote monitor the agent can
/// start it as late as its 300s request timeout, and inside the container
/// it is killed [`FORCED_DROP_RUN_SECS`] + [`FORCED_DROP_KILL_AFTER_SECS`]
/// after it starts. Ten minutes is well past both (CodeRabbit on #2322).
///
/// [`FORCED_DROP_RUN_SECS`]: temps_providers_postgres::cluster_membership::FORCED_DROP_RUN_SECS
/// [`FORCED_DROP_KILL_AFTER_SECS`]: temps_providers_postgres::cluster_membership::FORCED_DROP_KILL_AFTER_SECS
pub(crate) const DROP_MARK_SETTLED_SECS: i64 = 10 * 60;

/// The longest a forced drop can still change the monitor after the sweep
/// sent it: the remote agent's request timeout plus the drop's run and kill
/// bounds inside the monitor's container.
const LONGEST_DROP_SECS: u64 = 300
    + temps_providers_postgres::cluster_membership::FORCED_DROP_RUN_SECS
    + temps_providers_postgres::cluster_membership::FORCED_DROP_KILL_AFTER_SECS;
const _: () = assert!(LONGEST_DROP_SECS < DROP_MARK_SETTLED_SECS as u64);

/// Data members whose drop record the monitor contradicts: recorded more
/// than [`DROP_MARK_SETTLED_SECS`] before `now`, yet the monitor `rows`
/// vouch for them (fresh and healthy). The drop was recorded before it ran
/// and then failed (see `drop_each_rechecked`), so they are still
/// registered and serving; their record is cleared so their node's
/// recovery puts them back to `running`.
pub(crate) fn drop_marks_the_monitor_contradicts(
    members: &[ServiceMemberInfo],
    rows: &[MonitorRow<'_>],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<i32> {
    members
        .iter()
        .filter(|m| is_role_data_member(&m.role))
        .filter(|m| {
            m.monitor_dropped_at
                .is_some_and(|at| (now - at).num_seconds() >= DROP_MARK_SETTLED_SECS)
        })
        .filter(|m| {
            let legacy = format!("node-{}", m.ordinal);
            rows.iter().any(|row| {
                (row.name == m.container_name || row.name == legacy)
                    && crate::services::cluster_state::monitor_vouches(
                        row.health,
                        row.seconds_since_report,
                    )
            })
        })
        .map(|m| m.id)
        .collect()
}

/// [`down_data_members`] judged against the monitor `rows` just read: a
/// member marked lost that the monitor hears serving is not down.
fn down_members_in(
    members: &[ServiceMemberInfo],
    rows: &[ClusterMemberHealth],
) -> Vec<DownDataMember> {
    let rows: Vec<MonitorRow<'_>> = rows
        .iter()
        .map(|row| MonitorRow {
            name: &row.nodename,
            health: row.health,
            seconds_since_report: row.seconds_since_report,
        })
        .collect();
    down_data_members(members, &rows, chrono::Utc::now())
}

/// A cluster whose members include one lost with its node is at best
/// degraded (F-ha-12): once dropped from the monitor it no longer shows in
/// the monitor's states, which may all read healthy.
fn with_lost_members(
    status: HealthProbeStatus,
    error_message: Option<String>,
    lost: &[String],
    data_members: usize,
) -> (HealthProbeStatus, Option<String>) {
    if lost.is_empty() {
        return (status, error_message);
    }
    let note = format!(
        "Degraded: {} of {} data members lost with their node ({}); remove {} and add a \
         replica on another node",
        lost.len(),
        data_members.max(lost.len()),
        lost.join(", "),
        if lost.len() == 1 { "it" } else { "them" }
    );
    match status {
        HealthProbeStatus::Operational => (HealthProbeStatus::Degraded, Some(note)),
        other => (
            other,
            Some(match error_message {
                Some(message) => format!("{note}. {message}"),
                None => note,
            }),
        ),
    }
}

/// A cluster with a running data member the monitor does not list past its
/// join window is at best degraded (F-ha-18): the monitor's states may all
/// read healthy, yet that member cannot take over.
fn with_unregistered_members(
    status: HealthProbeStatus,
    error_message: Option<String>,
    unregistered: &[String],
) -> (HealthProbeStatus, Option<String>) {
    if unregistered.is_empty() {
        return (status, error_message);
    }
    let note = unregistered_members_note(unregistered);
    match status {
        HealthProbeStatus::Operational => (HealthProbeStatus::Degraded, Some(note)),
        other => (
            other,
            Some(match error_message {
                Some(message) => format!("{note}. {message}"),
                None => note,
            }),
        ),
    }
}

/// The sentence naming the running data members the monitor does not list,
/// and what to do: shared by the probe verdict and the protection detail.
pub(crate) fn unregistered_members_note(unregistered: &[String]) -> String {
    let (they, are) = if unregistered.len() == 1 {
        ("it", "is")
    } else {
        ("them", "are")
    };
    format!(
        "Degraded: data member(s) {} {are} running but not registered with the \
         pg_auto_failover monitor (dropped from it while lost with their node, or never \
         joined), so {} cannot take over and will not rejoin on {} own; remove {they} and \
         add a replica",
        unregistered.join(", "),
        if unregistered.len() == 1 {
            "it"
        } else {
            "they"
        },
        if unregistered.len() == 1 {
            "its"
        } else {
            "their"
        },
    )
}

pub(super) fn format_pg_error<E: std::error::Error>(err: &E) -> String {
    let mut out = err.to_string();
    let mut cause: Option<&dyn std::error::Error> = err.source();
    while let Some(c) = cause {
        let s = c.to_string();
        if !s.is_empty() {
            out.push_str(": ");
            out.push_str(&s);
        }
        cause = c.source();
    }
    out
}

/// Fold the managed-superuser check into a cluster's probe result: a
/// refused login degrades an otherwise operational cluster and is reported
/// next to any member problem. A cluster that is already down stays down.
fn with_superuser_verdict(
    status: HealthProbeStatus,
    error_message: Option<String>,
    superuser_refused: Option<String>,
) -> (HealthProbeStatus, Option<String>) {
    let Some(refused) = superuser_refused else {
        return (status, error_message);
    };
    if matches!(status, HealthProbeStatus::Down) {
        return (status, error_message);
    }
    let message = match error_message {
        Some(existing) => format!("{existing}; {refused}"),
        None => refused,
    };
    (HealthProbeStatus::Degraded, Some(message))
}

fn compute_uptime_percent(entries: &[HealthCheckEntry], window_hours: i64) -> Option<f64> {
    if entries.is_empty() {
        return None;
    }

    let cutoff = chrono::Utc::now() - chrono::Duration::hours(window_hours);
    let mut total = 0usize;
    let mut operational = 0usize;

    for entry in entries {
        let Ok(ts) = chrono::DateTime::parse_from_rfc3339(&entry.checked_at) else {
            continue;
        };
        if ts.with_timezone(&chrono::Utc) < cutoff {
            continue;
        }
        total += 1;
        if entry.status == "operational" {
            operational += 1;
        }
    }

    if total == 0 {
        None
    } else {
        Some((operational as f64 / total as f64) * 100.0)
    }
}

/// The monitor's row for each registered data node, read by
/// [`ExternalServiceManager::cluster_health`]; parse a row with
/// [`monitor_node_row`].
pub(crate) const MONITOR_NODES_QUERY: &str =
    "SELECT nodename::text, nodehost::text, nodeport::int4, \
            reportedstate::text, goalstate::text, \
            health::int4, \
            EXTRACT(EPOCH FROM (now() - reporttime))::int8 AS sec_since_report, \
            candidatepriority::int4, \
            replicationquorum::bool, \
            nodeid::int8, \
            (reportedlsn - '0/0'::pg_lsn)::int8 AS reported_lsn \
     FROM pgautofailover.node";

/// A [`MONITOR_NODES_QUERY`] row: the node's monitor `nodeid` and its
/// member health, before replication state is joined in.
pub(crate) fn monitor_node_row(row: &tokio_postgres::Row) -> (i64, ClusterMemberHealth) {
    (
        row.get(9),
        ClusterMemberHealth {
            nodename: row.get(0),
            nodehost: row.get(1),
            nodeport: row.get(2),
            reported_state: row.get(3),
            goal_state: row.get(4),
            health: row.get(5),
            seconds_since_report: row.get(6),
            candidate_priority: row.get(7),
            replication_quorum: row.get(8),
            sync_state: None,
            replay_lag_ms: None,
            reported_lsn: row.try_get(10).ok().flatten(),
        },
    )
}

/// How long [`probe_app_access`] waits for the login, then for its answer.
const APP_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Log in to the primary at `host:port` as the cluster's app user, as an
/// app would, and say whether a new session may write (F-ha-22): the
/// connection, for further reads, and what the login found. A login that
/// fails for any other reason than `pg_hba.conf` rejecting it (a timeout, a
/// network error, a wrong password) says nothing about the fence: `None`.
pub(crate) async fn probe_app_access(
    host: &str,
    port: u16,
    user: &str,
    password: &str,
    database: &str,
) -> (Option<tokio_postgres::Client>, Option<PrimaryAppAccess>) {
    let connected = tokio::time::timeout(
        APP_PROBE_TIMEOUT,
        temps_providers_postgres::query::connect_with_private_tls_ladder(
            host, port, user, password, database,
        ),
    )
    .await;
    let client = match connected {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            return (
                None,
                login_rejected_by_hba(&error.to_string()).then_some(PrimaryAppAccess::Rejected),
            )
        }
        Err(_) => return (None, None),
    };
    let read_only = tokio::time::timeout(
        APP_PROBE_TIMEOUT,
        client.query_one("SHOW transaction_read_only", &[]),
    )
    .await;
    let access = match read_only {
        Ok(Ok(row)) => match row.try_get::<_, String>(0).ok().as_deref() {
            Some("on") => Some(PrimaryAppAccess::ReadOnly),
            Some("off") => Some(PrimaryAppAccess::Writable),
            _ => None,
        },
        _ => None,
    };
    (Some(client), access)
}

/// Whether a failed login's error is PostgreSQL's `pg_hba.conf` rejecting
/// it (a `reject` rule, the switchover fence's), in the server's English
/// messages, which Temps' cluster images use. In any other language the
/// check says nothing, and the verdict stays the monitor's.
fn login_rejected_by_hba(error: &str) -> bool {
    error.contains("pg_hba.conf rejects connection")
}

/// A report of the monitor's nodes from the [`MONITOR_NODES_QUERY`] rows
/// `rows`, without replication state or Temps' own member records.
pub(crate) fn monitor_report_from_rows(rows: &[tokio_postgres::Row]) -> ClusterHealthReport {
    let mut report = ClusterHealthReport::unreadable(0, String::new());
    report.monitor_error = None;
    report.members = rows.iter().map(|row| monitor_node_row(row).1).collect();
    report
}

impl ExternalServiceManager {
    /// Whether the most recent probe found this service operational.
    ///
    /// Reads the verdict `ExternalServiceHealthMonitor` persists on the row
    /// rather than probing inline, so polling this can't stall on a service
    /// that is unreachable. `degraded` reports `false` here; callers that
    /// need the distinction should read the health snapshot instead.
    ///
    /// This used to return a hardcoded `false` while still doing the lookup,
    /// so `GET /external-services/{id}/health` reported every service as
    /// unhealthy — including ones the monitor had just marked operational.
    pub async fn check_service_health(
        &self,
        service_id: i32,
    ) -> Result<bool, ExternalServiceError> {
        let service = self.get_service(service_id).await?;

        Ok(service.health_status.as_deref() == Some(HealthProbeStatus::Operational.as_str()))
    }

    /// Return the current health status for many services in one query, or for
    /// every service when no ids are given.
    /// Used by the Storage list page to render per-row status dots without
    /// issuing one HTTP request per service.
    pub async fn list_health_statuses(
        &self,
        service_ids: &[i32],
    ) -> Result<Vec<ServiceHealthStatusEntry>, ExternalServiceError> {
        self.health_statuses_of(external_services::Entity::find(), service_ids)
            .await
    }

    /// [`Self::list_health_statuses`] for the services that
    /// [`Self::list_project_accessible_services_paginated`] lists. Other ids
    /// are left out, like ids that do not exist.
    pub async fn list_project_accessible_health_statuses(
        &self,
        service_ids: &[i32],
        hidden_project_ids: &[i32],
        creator_user_id: i32,
    ) -> Result<Vec<ServiceHealthStatusEntry>, ExternalServiceError> {
        self.health_statuses_of(
            project_accessible_services(hidden_project_ids, creator_user_id),
            service_ids,
        )
        .await
    }

    async fn health_statuses_of(
        &self,
        mut services: Select<external_services::Entity>,
        service_ids: &[i32],
    ) -> Result<Vec<ServiceHealthStatusEntry>, ExternalServiceError> {
        if !service_ids.is_empty() {
            services =
                services.filter(external_services::Column::Id.is_in(service_ids.iter().copied()));
        }
        let rows = services.all(self.db.as_ref()).await?;

        Ok(rows
            .into_iter()
            .map(|r| ServiceHealthStatusEntry {
                service_id: r.id,
                status: r.health_status,
                last_checked_at: r.last_health_check_at.map(|t| t.to_rfc3339()),
                consecutive_failures: r.consecutive_health_failures,
            })
            .collect())
    }

    /// Return the persisted health snapshot for a service (status, last error,
    /// and the most recent check history). Written by
    /// `ExternalServiceHealthMonitor` on each probe cycle.
    pub async fn get_health_snapshot(
        &self,
        service_id: i32,
        history_limit: u64,
    ) -> Result<ServiceHealthSnapshot, ExternalServiceError> {
        let service = self.get_service(service_id).await?;

        let history = external_service_health_checks::Entity::find()
            .filter(external_service_health_checks::Column::ServiceId.eq(service_id))
            .order_by_desc(external_service_health_checks::Column::CheckedAt)
            .paginate(self.db.as_ref(), history_limit.clamp(1, 200))
            .fetch_page(0)
            .await?;

        let recent_checks = history
            .into_iter()
            .map(|row| HealthCheckEntry {
                checked_at: row.checked_at.to_rfc3339(),
                status: row.status,
                response_time_ms: row.response_time_ms,
                error_message: row.error_message,
            })
            .collect::<Vec<_>>();

        // Most recent response time (first entry when sorted DESC).
        let response_time_ms = recent_checks.first().and_then(|c| c.response_time_ms);

        // 24h uptime percentage based on stored history.
        let uptime_24h_percent = compute_uptime_percent(&recent_checks, 24);

        let reached_threshold = service.consecutive_health_failures
            >= crate::health_monitor::CONSECUTIVE_FAILURES_BEFORE_ALERT;
        let down_alarm = if reached_threshold {
            self.open_down_alarm(service_id).await?
        } else {
            None
        };
        let alarm_project_id = if reached_threshold {
            crate::health_monitor::alarm_project_id(self.db.as_ref(), service_id).await?
        } else {
            None
        };

        Ok(ServiceHealthSnapshot {
            service_id,
            status: service.health_status,
            last_checked_at: service.last_health_check_at.map(|t| t.to_rfc3339()),
            last_error: service.last_health_error,
            consecutive_failures: service.consecutive_health_failures,
            response_time_ms,
            uptime_24h_percent,
            recent_checks,
            down_alarm,
            alarm_project_id,
        })
    }

    /// The newest unresolved down alarm the health monitor raised for this
    /// service, if any. An alarm row is what the monitor actually records;
    /// whether a notification reached anyone is not tracked per alarm.
    async fn open_down_alarm(
        &self,
        service_id: i32,
    ) -> Result<Option<ServiceDownAlarm>, ExternalServiceError> {
        use temps_alarms::alarm_service::{AlarmStatus, AlarmType};

        let alarm = temps_entities::alarms::Entity::find()
            .filter(temps_entities::alarms::Column::ServiceId.eq(service_id))
            .filter(
                temps_entities::alarms::Column::AlarmType
                    .eq(AlarmType::ExternalServiceDown.as_str()),
            )
            .filter(temps_entities::alarms::Column::Status.ne(AlarmStatus::Resolved.as_str()))
            .order_by_desc(temps_entities::alarms::Column::FiredAt)
            .one(self.db.as_ref())
            .await?;

        Ok(alarm.map(|alarm| ServiceDownAlarm {
            alarm_id: alarm.id,
            status: alarm.status,
            fired_at: alarm.fired_at,
            silenced_until: alarm.silenced_until,
        }))
    }

    /// [`with_lost_members`] for a cluster's `members`: those lost with
    /// their node ([`member_lost_with_its_node`]), judged against the monitor
    /// `rows` just read, so a member the monitor hears serving is not lost
    /// while its worker's agent is silent.
    fn with_lost_members_verdict(
        members: &[ServiceMemberInfo],
        rows: &[MonitorRow<'_>],
        status: HealthProbeStatus,
        error_message: Option<String>,
    ) -> (HealthProbeStatus, Option<String>) {
        let data: Vec<&ServiceMemberInfo> = members
            .iter()
            .filter(|m| is_role_data_member(&m.role))
            .collect();
        let lost: Vec<String> = data
            .iter()
            .filter(|m| member_lost_with_its_node(m, rows))
            .map(|m| m.container_name.clone())
            .collect();
        let now = chrono::Utc::now();
        let unregistered: Vec<String> = data
            .iter()
            .filter(|m| {
                !member_lost_with_its_node(m, rows) && unregistered_past_join_window(m, rows, now)
            })
            .map(|m| m.container_name.clone())
            .collect();
        let (status, error_message) = with_lost_members(status, error_message, &lost, data.len());
        with_unregistered_members(status, error_message, &unregistered)
    }

    /// Clear the drop record of every member of cluster `service_id` the
    /// monitor `rows` just read vouch for (see
    /// [`drop_marks_the_monitor_contradicts`]). No query unless one has
    /// such a record; logged, never failed.
    async fn clear_contradicted_drop_marks(
        &self,
        service_id: i32,
        members: &[ServiceMemberInfo],
        rows: &[MonitorRow<'_>],
    ) {
        let now = chrono::Utc::now();
        let ids = drop_marks_the_monitor_contradicts(members, rows, now);
        if ids.is_empty() {
            return;
        }
        let settled = now - chrono::Duration::seconds(DROP_MARK_SETTLED_SECS);
        let cleared = temps_entities::service_members::Entity::update_many()
            .col_expr(
                temps_entities::service_members::Column::MonitorDroppedAt,
                sea_orm::sea_query::Expr::value(Option::<chrono::DateTime<chrono::Utc>>::None),
            )
            .col_expr(
                temps_entities::service_members::Column::UpdatedAt,
                sea_orm::sea_query::Expr::value(now),
            )
            .filter(temps_entities::service_members::Column::Id.is_in(ids.clone()))
            .filter(temps_entities::service_members::Column::MonitorDroppedAt.lte(settled))
            .exec(self.db.as_ref())
            .await;
        match cleared {
            Ok(result) if result.rows_affected > 0 => info!(
                service_id,
                member_ids = ?ids,
                "The monitor vouches for cluster members whose drop was recorded but did not \
                 go through; cleared the record"
            ),
            Ok(_) => {}
            Err(error) => warn!(
                service_id,
                member_ids = ?ids,
                error = %error,
                "Could not clear the drop record of cluster members the monitor vouches for; \
                 retrying on the next health check"
            ),
        }
    }

    /// Health-probe a cluster service by fanning out to:
    ///   1. The pg_auto_failover monitor (proves the cluster's control plane
    ///      is alive and we can read state from it).
    ///   2. Each data member's `pgautofailover.node` reported state, read
    ///      *through* the monitor (no per-member network call needed).
    ///
    /// Why not direct `tokio_postgres::connect(member, password)`:
    /// the monitor already aggregates every member's state, and it accepts
    /// `autoctl_node` (SCRAM, with the cluster's generated password) from
    /// any address — the same path the data nodes themselves use to
    /// register, so we know it works.
    ///
    /// Aggregation rules:
    /// - Monitor reachable + every reported data node in a healthy state
    ///   → `Operational`.
    /// - Monitor reachable + at least one data node not healthy, or a data
    ///   member lost with its node → `Degraded` (with per-member states
    ///   listed).
    /// - Monitor reachable + no reachable node in a writable state, and no
    ///   failover in flight → `Down`: every linked app's writes fail.
    /// - Monitor unreachable → `Down` (with full error chain).
    /// - No monitor row at all → `Down` ("no monitor in cluster").
    pub async fn probe_cluster(&self, service: &external_services::Model) -> ClusterProbeResult {
        use std::time::{Duration, Instant};

        const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

        let members = match self.get_service_members(service.id).await {
            Ok(m) => m,
            Err(e) => {
                return ClusterProbeResult::down(format!(
                    "Failed to load cluster members for service {}: {}",
                    service.id, e
                ));
            }
        };

        let monitor = members.iter().find(|m| is_role_monitor(&m.role));
        let monitor = match monitor {
            Some(m) => m,
            None => {
                return ClusterProbeResult::down(format!(
                    "Cluster service {} has no monitor member",
                    service.id
                ));
            }
        };

        // `monitor.port` is the host port the lifecycle hook published.
        let monitor_host = match control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        {
            Ok(host) => host,
            Err(reason) => {
                return ClusterProbeResult::down(format!(
                    "Cannot reach the monitor of cluster service {}: {reason}",
                    service.id
                ))
            }
        };
        let monitor_port = match cluster_monitor_port(&monitor.container_name, monitor.port) {
            Ok(port) => port,
            Err(reason) => {
                return ClusterProbeResult::down(format!(
                    "Cannot reach the monitor of cluster service {}: {reason}",
                    service.id
                ))
            }
        };

        // SECURITY: `sslmode=require` prevents tokio-postgres from silently
        // accepting a cleartext socket; `autoctl_node` authenticates with
        // SCRAM, which never puts the password itself on the wire. See
        // `monitor_connection_string`.
        let auth = match crate::externalsvc::postgres_cluster::load_cluster_auth_secrets(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            service.id,
        )
        .await
        {
            Ok(auth) => auth,
            Err(e) => return ClusterProbeResult::down(e.to_string()),
        };
        let conn_str = crate::externalsvc::postgres_cluster::monitor_connection_string(
            &monitor_host,
            monitor_port,
            auth.as_ref(),
        );

        let start = Instant::now();
        let connect = tokio::time::timeout(
            PROBE_TIMEOUT,
            temps_providers_postgres::query::connect_with_self_signed_tls(&conn_str),
        )
        .await;

        let client = match connect {
            Err(_) => {
                return ClusterProbeResult::down(format!(
                    "Monitor probe to {monitor_host}:{monitor_port} timed out after {}s",
                    PROBE_TIMEOUT.as_secs()
                ));
            }
            Ok(Err(e)) => {
                return ClusterProbeResult::down(format!(
                    "Monitor connect to {monitor_host}:{monitor_port} failed: {}",
                    format_pg_error(&e)
                ));
            }
            Ok(Ok(client)) => client,
        };

        // Read per-data-node reportedstate from the monitor. The monitor's
        // pgautofailover.node table holds one row per registered data node.
        let rows_result = tokio::time::timeout(
            PROBE_TIMEOUT,
            client.query(
                // `health` matters as much as `reportedstate`: when every node
                // dies at once the monitor has nothing to promote, so the FSM
                // leaves the last reported states in place and a dead cluster
                // still reads as `primary`/`secondary`. Only `health` reveals
                // it. (-1 = not yet checked, 0 = failing, 1 = responding.)
                // The report's age tells a keeper that went silent from one
                // that answers: only the latter can be failing over.
                "SELECT nodename::text, nodehost::text, reportedstate::text, health, \
                 EXTRACT(EPOCH FROM (now() - reporttime))::int8 \
                 FROM pgautofailover.node",
                &[],
            ),
        )
        .await;

        // Drop the client to close the connection cleanly. The driver task
        // is owned by `connect_with_self_signed_tls` and exits when the
        // client handle is dropped.
        drop(client);

        let rows = match rows_result {
            Err(_) => {
                return ClusterProbeResult::down(format!(
                    "Monitor query to {monitor_host}:{monitor_port} timed out after {}s",
                    PROBE_TIMEOUT.as_secs()
                ));
            }
            Ok(Err(e)) => {
                return ClusterProbeResult::down(format!(
                    "Monitor query failed at {monitor_host}:{monitor_port}: {}",
                    format_pg_error(&e)
                ));
            }
            Ok(Ok(r)) => r,
        };

        let elapsed_ms = start.elapsed().as_millis();
        let response_time_ms = i32::try_from(elapsed_ms).ok();

        if rows.is_empty() {
            // Monitor reachable but no data nodes registered — cluster is
            // half-built. Treat as Down so it's visibly broken, and say where
            // to look: the monitor is fine, the data members never reached it.
            let data_members = members.iter().filter(|m| !is_role_monitor(&m.role)).count();
            return ClusterProbeResult::down(format!(
                "Monitor at {monitor_host}:{monitor_port} reports zero data nodes: none of the \
                 cluster's {data_members} data member(s) has registered with it. Data members \
                 register by connecting to the monitor, so check their container logs for \
                 pg_autoctl connection errors"
            ));
        }

        let states: Vec<ClusterNodeState> = rows
            .iter()
            .map(|row| ClusterNodeState {
                name: row.get::<_, &str>(0).to_string(),
                state: row.get::<_, &str>(2).to_string(),
                health: row.get::<_, i32>(3),
                seconds_since_report: row.get::<_, Option<i64>>(4).unwrap_or(0),
            })
            .collect();

        let (status, error_message) = classify_cluster_states(service.id, &states);
        let rows: Vec<MonitorRow<'_>> = states
            .iter()
            .map(|state| MonitorRow {
                name: &state.name,
                health: state.health,
                seconds_since_report: state.seconds_since_report,
            })
            .collect();
        let (status, error_message) =
            Self::with_lost_members_verdict(&members, &rows, status, error_message);
        self.clear_contradicted_drop_marks(service.id, &members, &rows)
            .await;

        // The monitor only proves the cluster's members are alive. Linked
        // apps also need the managed superuser to log in on the primary;
        // check that, re-apply the password when it is refused (bounded
        // backoff), and report the cluster degraded until it works.
        // The primary comes from the monitor rows just read, so the check
        // costs one login. No unique healthy primary: skip it this cycle
        // (the member states above already explain why).
        let primary = if matches!(status, HealthProbeStatus::Down) {
            None
        } else {
            super::cluster_superuser::primary_from_monitor_states(&states, &members)
        };
        let superuser = match primary {
            Some(primary) => self.heal_cluster_superuser(service, primary).await,
            None => None,
        };
        let (status, error_message) = with_superuser_verdict(status, error_message, superuser);
        ClusterProbeResult {
            status,
            response_time_ms,
            error_message,
        }
    }

    /// Read per-member health for a cluster from the monitor + the current
    /// primary. Used by the UI's Members table — gives one row per data
    /// node with role, reported state, replication sync state, and
    /// replay lag in ms.
    ///
    /// Two queries:
    /// 1. `pgautofailover.node` from the monitor (TLS, autoctl_node) —
    ///    authoritative for `reportedstate` / `candidatepriority` /
    ///    `replicationquorum`.
    /// 2. `pg_stat_replication` from the current primary (credential-safe TLS
    ///    ladder, application user) — gives `sync_state` and `replay_lag` per
    ///    streaming replica, joined to step 1 by `application_name = nodename`.
    ///
    /// Best-effort on (2): if the primary is briefly unreachable mid-failover,
    /// the per-member sync_state/replay_lag fields are left `None` and the
    /// caller can still render the topology view.
    /// The connection string to cluster `service_id`'s monitor at
    /// `host:port`, with its credentials when they can be loaded.
    ///
    /// SECURITY: keeps `sslmode=require`: the self-signed connector may skip
    /// certificate authentication, but it must never downgrade this socket
    /// to cleartext. `autoctl_node` authenticates with SCRAM.
    pub(super) async fn monitor_conn_string(
        &self,
        service_id: i32,
        host: &str,
        port: i32,
    ) -> String {
        let monitor_auth = match crate::externalsvc::postgres_cluster::load_cluster_auth_secrets(
            self.db.as_ref(),
            self.encryption_service.as_ref(),
            service_id,
        )
        .await
        {
            Ok(auth) => auth,
            Err(e) => {
                warn!(
                    service_id,
                    error = %e,
                    "Could not load cluster monitor credentials; probing without them"
                );
                None
            }
        };
        crate::externalsvc::postgres_cluster::monitor_connection_string(
            host,
            port,
            monitor_auth.as_ref(),
        )
    }

    pub async fn cluster_health(&self, service: &external_services::Model) -> ClusterHealthReport {
        use std::time::{Duration, Instant};
        const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

        // ---- locate the monitor ----
        let members = match self.get_service_members(service.id).await {
            Ok(m) => m,
            Err(e) => {
                return ClusterHealthReport::unreadable(
                    0,
                    format!(
                        "Failed to load cluster members for service {}: {}",
                        service.id, e
                    ),
                );
            }
        };
        // Every data member but the primary is meant to be a standby.
        let configured_standbys = members
            .iter()
            .filter(|m| is_role_data_member(&m.role))
            .count()
            .saturating_sub(1);
        let monitor = match members.iter().find(|m| is_role_monitor(&m.role)) {
            Some(m) => m,
            None => {
                return ClusterHealthReport::unreadable(
                    0,
                    format!("Cluster service {} has no monitor member", service.id),
                );
            }
        };

        let monitor_host = match control_plane_member_dial_host(
            self.db.as_ref(),
            monitor.node_id,
            &monitor.container_name,
        )
        .await
        {
            Ok(host) => host,
            Err(reason) => {
                return ClusterHealthReport::unreadable(
                    0,
                    format!(
                        "Cannot reach the monitor of cluster service {}: {reason}",
                        service.id
                    ),
                );
            }
        };
        let monitor_port = match cluster_monitor_port(&monitor.container_name, monitor.port) {
            Ok(port) => port,
            Err(reason) => {
                return ClusterHealthReport::unreadable(
                    0,
                    format!(
                        "Cannot reach the monitor of cluster service {}: {reason}",
                        service.id
                    ),
                );
            }
        };

        let monitor_conn_str = self
            .monitor_conn_string(service.id, &monitor_host, monitor_port)
            .await;

        let start = Instant::now();
        let monitor_client = match tokio::time::timeout(
            PROBE_TIMEOUT,
            temps_providers_postgres::query::connect_with_self_signed_tls(&monitor_conn_str),
        )
        .await
        {
            Err(_) => {
                return ClusterHealthReport::unreadable(
                    PROBE_TIMEOUT.as_millis() as i64,
                    format!(
                        "Monitor probe to {monitor_host}:{monitor_port} timed out after {}s",
                        PROBE_TIMEOUT.as_secs()
                    ),
                );
            }
            Ok(Err(e)) => {
                return ClusterHealthReport::unreadable(
                    0,
                    format!(
                        "Monitor connect to {monitor_host}:{monitor_port} failed: {}",
                        format_pg_error(&e)
                    ),
                );
            }
            Ok(Ok(client)) => client,
        };

        let nodes_rows = match tokio::time::timeout(
            PROBE_TIMEOUT,
            monitor_client.query(MONITOR_NODES_QUERY, &[]),
        )
        .await
        {
            Err(_) => {
                return ClusterHealthReport::unreadable(
                    start.elapsed().as_millis() as i64,
                    format!("Monitor query to {monitor_host}:{monitor_port} timed out"),
                );
            }
            Ok(Err(e)) => {
                return ClusterHealthReport::unreadable(
                    start.elapsed().as_millis() as i64,
                    format!(
                        "Monitor query failed at {monitor_host}:{monitor_port}: {}",
                        format_pg_error(&e)
                    ),
                );
            }
            Ok(Ok(rows)) => rows,
        };
        drop(monitor_client);

        let monitor_response_ms = start.elapsed().as_millis() as i64;

        // Build the per-member view from monitor rows. We'll fill
        // sync_state / replay_lag_ms in the next step from the primary.
        let mut by_name: std::collections::HashMap<String, ClusterMemberHealth> =
            std::collections::HashMap::new();
        let mut primary_member_name: Option<String> = None;
        // (nodeid, nodename, nodehost) — keys for the pg_stat_replication join.
        let mut replication_keys: Vec<(i64, String, String)> = Vec::new();
        for row in &nodes_rows {
            let (node_id, member) = monitor_node_row(row);
            replication_keys.push((node_id, member.nodename.clone(), member.nodehost.clone()));

            // Only treat a node as primary for the pg_stat_replication
            // join if pg_auto_failover *currently* believes it's primary
            // AND the node is healthy. A stale ghost-primary
            // (`reportedstate='primary'` but `health<=0`) would otherwise
            // route us to a dead host and the panel would lose sync data.
            if live_state_is_writable_primary(Some(&member.reported_state))
                && member.health == 1
                && member.seconds_since_report < 30
            {
                primary_member_name = Some(member.nodename.clone());
            }

            by_name.insert(member.nodename.clone(), member);
        }

        // ---- replication state from the primary, best-effort ----
        //
        // We connect as the cluster's *application* user (whose hba was
        // opened by the node startup script in A1) — `autoctl_node` only
        // has hba access against the monitor's `pg_auto_failover` DB, not
        // the data nodes' `postgres` DB.
        //
        // The join key is `application_name`: pg_auto_failover names each
        // standby's walreceiver `pgautofailover_standby_<nodeid>`, and the
        // monitor rows carry `nodeid`. `client_addr` is only a fallback — it
        // is ambiguous when members share a host and rewritten by NAT (see
        // `replication_row_member`).
        // SECURITY: the monitor decides which persisted member is primary, but
        // never where credentials are sent. Resolve the selected nodename back
        // to the member row and its provisioned node address/port. A forged
        // monitor can therefore lie about state, but cannot redirect the
        // application password to its own `nodehost`/`nodeport`.
        let trusted_primary_endpoint = match primary_member_name
            .as_deref()
            .and_then(|name| trusted_primary_member(&members, name))
        {
            Some(member) => self.stored_member_endpoint(service.id, member).await.ok(),
            None => None,
        };

        let mut primary_app_access = None;
        let access_probe = self.switchovers.access_probe_begins(service.id);
        if let Some((primary_host, primary_port)) = trusted_primary_endpoint {
            let app_creds = self
                .get_service_parameters(service.id)
                .await
                .ok()
                .map(|params| {
                    let user = params
                        .get("username")
                        .and_then(|v| v.as_str())
                        .unwrap_or("postgres")
                        .to_string();
                    let password = params
                        .get("password")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let database = params
                        .get("database")
                        .and_then(|v| v.as_str())
                        .unwrap_or("postgres")
                        .to_string();
                    (user, password, database)
                });

            if let Some((user, password, database)) = app_creds {
                let (primary_client, access) =
                    probe_app_access(&primary_host, primary_port, &user, &password, &database)
                        .await;
                primary_app_access = access;
                if let Some(primary_client) = primary_client {
                    if let Ok(Ok(rep_rows)) = tokio::time::timeout(
                        PROBE_TIMEOUT,
                        primary_client.query(
                            "SELECT host(client_addr)::text AS client_host, \
                                    sync_state::text, \
                                    EXTRACT(EPOCH FROM replay_lag)::float8 * 1000.0 AS replay_lag_ms, \
                                    application_name::text \
                             FROM pg_stat_replication",
                            &[],
                        ),
                    )
                    .await
                    {
                        for row in &rep_rows {
                            let client_host: Option<String> = row.get(0);
                            let sync_state: String = row.get(1);
                            let replay_ms: Option<f64> = row.try_get(2).ok();
                            let application_name: String = row.get(3);
                            if let Some(member_name) = replication_row_member(
                                &application_name,
                                client_host.as_deref(),
                                &replication_keys,
                            ) {
                                if let Some(member) = by_name.get_mut(&member_name) {
                                    member.sync_state = Some(sync_state);
                                    member.replay_lag_ms = replay_ms.map(|v| v as i64);
                                }
                            }
                        }
                    }
                    drop(primary_client);
                }
            }
        }

        let primary_refusal = self.switchovers.note_primary_access(
            service.id,
            primary_member_name.as_deref(),
            primary_app_access,
            access_probe,
        );

        // Stable-order output: by candidate_priority desc, then nodename
        // ascending so the UI doesn't reshuffle on every poll.
        let mut rows: Vec<ClusterMemberHealth> = by_name.into_values().collect();
        rows.sort_by(|a, b| {
            b.candidate_priority
                .cmp(&a.candidate_priority)
                .then(a.nodename.cmp(&b.nodename))
        });
        let down_members = down_members_in(&members, &rows);
        let data_members = members
            .iter()
            .filter(|m| is_role_data_member(&m.role))
            .map(|m| crate::services::RecordedDataMember {
                container_name: m.container_name.clone(),
                ordinal: m.ordinal,
                status: m.status.clone(),
            })
            .collect();
        let members = rows;

        ClusterHealthReport {
            configured_standbys,
            down_members,
            data_members,
            checked_at: chrono::Utc::now(),
            monitor_response_ms,
            members,
            monitor_error: None,
            primary_app_access,
            primary_refusal,
        }
    }

    /// Run a standalone service's provider-authenticated health probe in the
    /// runtime that owns its container. The control plane retains scheduling,
    /// history, and alerting; only node-local execution crosses the agent API.
    pub async fn probe_service_health(
        &self,
        service: &external_services::Model,
    ) -> Result<crate::externalsvc::HealthProbeResult, ExternalServiceError> {
        let service_type = ServiceType::from_str(&service.service_type).map_err(|_| {
            ExternalServiceError::InvalidServiceType {
                id: service.id,
                service_type: service.service_type.clone(),
            }
        })?;
        let service_config = self.get_service_config(service.id).await?;

        if let ServiceExecutionRoute::Remote(node_id) = service_execution_route(service.node_id) {
            info!(
                service_id = service.id,
                node_id, "Dispatching external-service health probe to owning node"
            );
            let client = self.get_remote_client(node_id).await?;
            return client
                .probe_health(crate::remote_service_client::RemoteHealthProbeRequest {
                    service_config,
                })
                .await
                .map(|response| response.result)
                .map_err(|error| ExternalServiceError::InternalError {
                    reason: format!(
                        "Failed to probe service {} on node {}: {}",
                        service.id, node_id, error
                    ),
                });
        }

        let service_instance = self.create_service_instance_for_parameter_value(
            service.name.clone(),
            service_type,
            &service_config.parameters,
        )?;
        service_instance
            .health_probe(service_config)
            .await
            .map_err(|error| {
                ExternalServiceError::from_engine(service.id, error, |error| {
                    ExternalServiceError::InternalError {
                        reason: format!(
                            "Local health probe failed for service {}: {}",
                            service.id, error
                        ),
                    }
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use crate::externalsvc::HealthProbeStatus;
    use crate::services::test_support::*;

    #[test]
    fn a_member_marked_lost_with_its_node_is_down_and_lost() {
        let mut on_lost = service_member_info(2, "app-ha-1", "replica", "running");
        on_lost.node_id = Some(11);
        on_lost.status = crate::services::MEMBER_STATUS_UNREACHABLE.to_string();
        let mut elsewhere = service_member_info(3, "app-ha-2", "replica", "running");
        elsewhere.node_id = Some(12);
        let down = super::down_data_members(&[on_lost, elsewhere], &[], chrono::Utc::now());
        assert_eq!(
            down,
            vec![crate::services::types::DownDataMember {
                container_name: "app-ha-1".to_string(),
                provisioning_failed: false,
                lost: true,
                unregistered: false,
                ordinal: 2,
            }]
        );
    }

    /// Greptile on #2306: a worker whose agent stopped reporting gets its
    /// member marked `unreachable` by the node failover, but while the
    /// monitor hears that member's PostgreSQL (healthy, reported within
    /// 30s) it serves: the verdict does not call it lost or down. Once the
    /// monitor stops vouching (its check fails, or its keeper is silent),
    /// the same mark makes it lost.
    #[test]
    fn a_member_the_monitor_hears_serving_is_not_lost_while_its_agent_is_silent() {
        let mut silent_agent = service_member_info(2, "app-ha-1", "replica", "running");
        silent_agent.node_id = Some(11);
        silent_agent.status = crate::services::MEMBER_STATUS_UNREACHABLE.to_string();
        let mut other = service_member_info(3, "app-ha-2", "replica", "running");
        other.node_id = Some(12);
        let members = [silent_agent, other];
        let row = |health, seconds_since_report| {
            [
                super::MonitorRow {
                    name: "app-ha-1",
                    health,
                    seconds_since_report,
                },
                super::MonitorRow {
                    name: "app-ha-2",
                    health: 1,
                    seconds_since_report: 1,
                },
            ]
        };

        // Agent silent, PostgreSQL healthy and heard from: not lost.
        let serving = row(1, 2);
        let (status, message) = super::ExternalServiceManager::with_lost_members_verdict(
            &members,
            &serving,
            HealthProbeStatus::Operational,
            None,
        );
        assert!(
            matches!(status, HealthProbeStatus::Operational),
            "{message:?}"
        );
        assert_eq!(message, None);
        assert!(super::down_data_members(&members, &serving, chrono::Utc::now()).is_empty());

        // Listed under its legacy `node-<ordinal>` name: the same.
        let legacy = [super::MonitorRow {
            name: "node-2",
            health: 1,
            seconds_since_report: 2,
        }];
        assert!(super::down_data_members(&members, &legacy, chrono::Utc::now()).is_empty());

        // The monitor's check fails, or its keeper went silent: lost.
        for (health, secs) in [(0, 2), (1, 45), (-1, 2)] {
            let rows = row(health, secs);
            let (status, message) = super::ExternalServiceManager::with_lost_members_verdict(
                &members,
                &rows,
                HealthProbeStatus::Operational,
                None,
            );
            assert!(
                matches!(status, HealthProbeStatus::Degraded),
                "health {health}, {secs}s: {message:?}"
            );
            let down = super::down_data_members(&members, &rows, chrono::Utc::now());
            assert_eq!(down.len(), 1);
            assert!(down[0].lost);
        }
        // No row at all (dropped from the monitor): lost.
        let (status, _) = super::ExternalServiceManager::with_lost_members_verdict(
            &members,
            &[],
            HealthProbeStatus::Operational,
            None,
        );
        assert!(matches!(status, HealthProbeStatus::Degraded));
    }

    /// F-ha-18: the old primary was dropped from the monitor while lost,
    /// then its node came back. The monitor lists only the promoted member.
    #[test]
    fn a_member_dropped_from_the_monitor_is_never_a_standby_being_set_up() {
        let now = chrono::Utc::now();
        let promoted = [super::MonitorRow {
            name: "app-ha-2",
            health: 1,
            seconds_since_report: 1,
        }];
        let mut old_primary = service_member_info(2, "app-ha-1", "replica", "running");
        old_primary.node_id = Some(11);
        old_primary.created_at = now - chrono::Duration::days(3);
        let mut survivor = service_member_info(3, "app-ha-2", "replica", "running");
        survivor.created_at = now - chrono::Duration::days(3);
        let down = |member: &crate::services::ServiceMemberInfo| {
            super::down_data_members(&[member.clone(), survivor.clone()], &promoted, now)
        };

        // The drop is recorded: lost, whatever its row's status says.
        let mut recorded = old_primary.clone();
        recorded.monitor_dropped_at = Some(now - chrono::Duration::minutes(10));
        let found = down(&recorded);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].lost && !found[0].unregistered, "{found:?}");

        // Dropped by an earlier release, no record, put back to `running`:
        // unregistered, not joining.
        let found = down(&old_primary);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].unregistered && !found[0].lost, "{found:?}");
        assert_eq!(found[0].container_name, "app-ha-1");

        // A member created minutes ago that has not registered yet is
        // joining: not down.
        let mut joining = old_primary.clone();
        joining.created_at = now - chrono::Duration::minutes(2);
        assert!(down(&joining).is_empty());
        // Nor is one listed under its legacy `node-N` name.
        let legacy = [
            promoted[0],
            super::MonitorRow {
                name: "node-2",
                health: 1,
                seconds_since_report: 1,
            },
        ];
        assert!(
            super::down_data_members(&[old_primary.clone(), survivor.clone()], &legacy, now)
                .is_empty()
        );

        // The probe verdict degrades an otherwise healthy cluster, naming it.
        let (status, message) = super::ExternalServiceManager::with_lost_members_verdict(
            &[old_primary, survivor],
            &promoted,
            HealthProbeStatus::Operational,
            None,
        );
        assert!(matches!(status, HealthProbeStatus::Degraded));
        let message = message.unwrap_or_default();
        assert!(
            message.contains("app-ha-1 is running but not registered")
                && message.contains("remove it and add a replica"),
            "{message}"
        );
    }

    /// CodeRabbit on #2322: a member whose drop was recorded but did not go
    /// through, which the monitor vouches for again once any drop would be
    /// over, has its record cleared; one recorded moments ago, or the
    /// monitor does not vouch for, keeps it.
    #[test]
    fn a_drop_record_the_monitor_contradicts_is_cleared_once_settled() {
        let now = chrono::Utc::now();
        let serving = [super::MonitorRow {
            name: "app-ha-1",
            health: 1,
            seconds_since_report: 2,
        }];
        let mut member = service_member_info(2, "app-ha-1", "replica", "unreachable");
        member.monitor_dropped_at = Some(now - chrono::Duration::minutes(11));
        assert_eq!(
            super::drop_marks_the_monitor_contradicts(std::slice::from_ref(&member), &serving, now),
            vec![2]
        );
        let mut recent = member.clone();
        recent.monitor_dropped_at = Some(now - chrono::Duration::minutes(6));
        assert!(super::drop_marks_the_monitor_contradicts(&[recent], &serving, now).is_empty());
        let silent = [super::MonitorRow {
            name: "app-ha-1",
            health: 0,
            seconds_since_report: 400,
        }];
        assert!(super::drop_marks_the_monitor_contradicts(
            std::slice::from_ref(&member),
            &silent,
            now
        )
        .is_empty());
        assert!(super::drop_marks_the_monitor_contradicts(&[member], &[], now).is_empty());
    }

    /// CodeRabbit on #2322: a running member the monitor lists but has not
    /// heard from in a minute is lost in the roster, so the protection
    /// verdict can tell it from a monitor registration with no member.
    #[test]
    fn a_member_the_monitor_no_longer_hears_is_lost_in_the_roster() {
        let members = [service_member_info(2, "app-ha-1", "replica", "running")];
        let silent = [super::MonitorRow {
            name: "app-ha-1",
            health: 0,
            seconds_since_report: 300,
        }];
        let down = super::down_data_members(&members, &silent, chrono::Utc::now());
        assert_eq!(down.len(), 1, "{down:?}");
        assert!(down[0].lost && !down[0].unregistered);
        let restarting = [super::MonitorRow {
            name: "app-ha-1",
            health: 0,
            seconds_since_report: 20,
        }];
        assert!(super::down_data_members(&members, &restarting, chrono::Utc::now()).is_empty());
    }

    /// F-ha-12: a cluster whose monitor reads healthy after the lost member
    /// was dropped is still degraded, and an outage keeps its status with
    /// the lost member named first.
    #[test]
    fn a_lost_member_degrades_the_health_verdict() {
        let lost = vec!["app-ha-1".to_string()];
        let (status, message) =
            super::with_lost_members(HealthProbeStatus::Operational, None, &lost, 2);
        assert!(matches!(status, HealthProbeStatus::Degraded));
        assert_eq!(
            message.as_deref(),
            Some(
                "Degraded: 1 of 2 data members lost with their node (app-ha-1); remove it and \
                 add a replica on another node"
            )
        );

        let (status, message) = super::with_lost_members(
            HealthProbeStatus::Down,
            Some("Cluster has no leader".to_string()),
            &lost,
            2,
        );
        assert!(matches!(status, HealthProbeStatus::Down));
        assert!(
            message
                .as_deref()
                .is_some_and(|m| m.starts_with("Degraded: 1 of 2") && m.ends_with("no leader")),
            "{message:?}"
        );

        let (status, message) =
            super::with_lost_members(HealthProbeStatus::Operational, None, &[], 2);
        assert!(matches!(status, HealthProbeStatus::Operational) && message.is_none());
    }

    #[test]
    fn a_stopped_or_exited_data_member_is_down_and_the_monitor_never_counts() {
        let members = vec![
            service_member_info(1, "app-ha-monitor", "monitor", "exited"),
            service_member_info(2, "app-ha-1", "primary", "running"),
            service_member_info(3, "app-ha-2", "replica", "exited"),
            service_member_info(4, "app-ha-3", "replica", "stopped"),
            service_member_info(5, "app-ha-4", "replica", "provisioning"),
            service_member_info(6, "app-ha-5", "replica", "failed"),
        ];
        let down =
            |name: &str, ordinal, provisioning_failed| crate::services::types::DownDataMember {
                container_name: name.to_string(),
                provisioning_failed,
                lost: false,
                unregistered: false,
                ordinal,
            };
        assert_eq!(
            super::down_data_members(&members, &[], chrono::Utc::now()),
            vec![
                down("app-ha-2", 3, false),
                down("app-ha-3", 4, false),
                down("app-ha-5", 6, true)
            ]
        );
    }

    /// A cluster whose monitor is fine but whose primary refuses the managed
    /// superuser is degraded, not operational: apps linked to it cannot log
    /// in. A cluster that is down stays down.
    #[test]
    fn a_refused_superuser_degrades_an_operational_cluster() {
        let refused = || Some("Apps cannot log in: primary member 'm-1' refuses ...".to_string());
        let (status, message) =
            super::with_superuser_verdict(HealthProbeStatus::Operational, None, refused());
        assert_eq!(status, HealthProbeStatus::Degraded);
        assert!(message.unwrap().contains("Apps cannot log in"));

        let (status, message) = super::with_superuser_verdict(
            HealthProbeStatus::Degraded,
            Some("standby 'm-2' is catchingup".into()),
            refused(),
        );
        assert_eq!(status, HealthProbeStatus::Degraded);
        let message = message.unwrap();
        assert!(message.contains("catchingup") && message.contains("Apps cannot log in"));

        let (status, message) = super::with_superuser_verdict(
            HealthProbeStatus::Down,
            Some("monitor down".into()),
            refused(),
        );
        assert_eq!(status, HealthProbeStatus::Down);
        assert_eq!(message.as_deref(), Some("monitor down"));

        let (status, message) =
            super::with_superuser_verdict(HealthProbeStatus::Operational, None, None);
        assert_eq!(status, HealthProbeStatus::Operational);
        assert_eq!(message, None);
    }

    /// `check_service_health` backed `GET /external-services/{id}/health` with
    /// a hardcoded `false`, so the endpoint called every service unhealthy no
    /// matter what the health monitor had just written to the row.
    #[tokio::test]
    async fn health_check_reports_the_monitors_verdict() {
        for (persisted, expected) in [
            (Some("operational"), true),
            (Some("degraded"), false),
            (Some("down"), false),
            (None, false),
        ] {
            let mut model = encrypted_service_model(1, serde_json::json!({}));
            model.health_status = persisted.map(String::from);
            let manager = mock_service_manager(vec![vec![model]]);

            assert_eq!(
                manager
                    .check_service_health(1)
                    .await
                    .expect("health lookup should succeed"),
                expected,
                "persisted health_status {persisted:?} should report {expected}"
            );
        }
    }
}
