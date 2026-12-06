// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  ClusterHealthReportResponse,
  ClusterMemberHealthResponse,
  ServiceMemberInfo,
} from '@/api/client'

import { bucketMemberHealth, type MemberHealthBucket } from './cluster-health'

/**
 * What the Cluster members card shows for one member: its role and its
 * state, read from the pg_auto_failover monitor rather than from the
 * container alone. A container can run for hours without its node ever
 * registering with the monitor; showing that as "Running" / "Replica"
 * hides exactly the failure the operator is looking for.
 */
export type BadgeVariant =
  'default' | 'secondary' | 'outline' | 'destructive' | 'warning-subtle'

export interface MemberBadge {
  label: string
  variant: BadgeVariant
  /** Tooltip explaining the label, when it needs one. */
  title?: string
}

export interface MemberPresentation {
  role: MemberBadge
  status: MemberBadge
  /**
   * Whether the monitor knows this member: `true` when it reports it,
   * `false` when the monitor answered without it, `undefined` when that is
   * not known (monitor unreachable or not yet asked, or the row is the
   * monitor itself).
   */
  registered: boolean | undefined
  /** The monitor reports this member as the writable primary. */
  isPrimary: boolean
  /**
   * Lost with its node (offline past the failover grace period) or silent
   * to the monitor: it serves nothing, so removing it never costs the
   * cluster a member it still has.
   */
  lost: boolean
  /**
   * A current answer says this member is not the primary: a fresh monitor
   * report (it is a standby, or the monitor has no record of it) or, before
   * the monitor is asked, its live state. `false` whenever the role is
   * unknown, so nothing that must not touch the primary acts on a guess.
   */
  confirmedNotPrimary: boolean
}

/** The cluster health query, as far as this card needs it. */
export interface ClusterHealthInput {
  report?: ClusterHealthReportResponse
  /** The health request itself failed (not the monitor). */
  failed?: boolean
}

type Member = Pick<
  ServiceMemberInfo,
  'role' | 'status' | 'container_name' | 'live_state' | 'ordinal'
>

/**
 * Whether the monitor's `nodename` is this member: its container name, or
 * `node-{ordinal}` for clusters created before members registered under
 * their container names.
 */
function isMemberNode(
  nodename: string,
  member: Pick<Member, 'container_name' | 'ordinal'>
): boolean {
  return (
    nodename === member.container_name || nodename === `node-${member.ordinal}`
  )
}

const BUCKET_STATUS: Record<MemberHealthBucket, MemberBadge> = {
  healthy: { label: 'Healthy', variant: 'default' },
  degraded: { label: 'Degraded', variant: 'warning-subtle' },
  down: { label: 'Down', variant: 'destructive' },
  unreachable: {
    label: 'Unreachable',
    variant: 'destructive',
    title: 'The monitor has not heard from this node recently',
  },
}

/**
 * The member's container should run and does not: it exited, died or is
 * missing. Temps starts it again on its own while the cluster is running.
 */
export const EXITED_MEMBER_STATUS = 'exited'

const EXITED_BADGE: MemberBadge = {
  label: 'Exited',
  variant: 'destructive',
  title:
    'The container is not running. While the cluster runs, Temps starts it ' +
    'again with a backoff; the health history shows each attempt.',
}

function containerStatus(status: string): MemberBadge {
  if (status === 'unreachable') {
    return {
      label: 'Node lost',
      variant: 'destructive',
      title:
        'The node this member runs on is offline and was failed over. ' +
        'Remove the member once another node is the primary.',
    }
  }
  if (status === EXITED_MEMBER_STATUS) return EXITED_BADGE
  return {
    label: status,
    variant:
      status === 'running'
        ? 'default'
        : status === 'failed'
          ? 'destructive'
          : status === 'creating'
            ? 'outline'
            : 'secondary',
  }
}

function isPrimaryState(state: string | null | undefined): boolean {
  return state === 'primary' || state === 'single'
}

/**
 * How long the monitor must have heard nothing from a member failing its
 * checks before it counts as lost; the server uses the same bound.
 */
const MEMBER_SILENT_AFTER_SECONDS = 60

/**
 * How long a member's keeper may go without reporting before its last state
 * is no longer trusted; the server uses the same bound for `live_state`.
 */
const KEEPER_SILENT_AFTER_SECONDS = 30

/** States in which a member takes writes; the server's list. */
const WRITABLE_STATES = ['primary', 'wait_primary', 'single', 'apply_settings']

/** `live_state` of a member lost with its node (see the API). */
export const LOST_LIVE_STATE = 'lost'
/** `live_state` of a member the monitor's health checks cannot reach. */
export const UNREACHABLE_LIVE_STATE = 'unreachable'

const LOST_ROLE: MemberBadge = {
  label: 'lost',
  variant: 'destructive',
  title:
    'Its node was lost: offline past the failover grace period, so this ' +
    'member is not serving. Temps drops such a member from the failover ' +
    'monitor so the other members can elect a primary, and raises an alarm ' +
    'either way. Remove it and add a replica on another node.',
}

const LOST_STATUS: MemberBadge = {
  label: 'Lost',
  variant: 'destructive',
  title: LOST_ROLE.title,
}

function unreachableRole(lastState: string): MemberBadge {
  return {
    ...UNKNOWN_ROLE,
    title:
      'The monitor cannot reach this member, so its role is unknown. It ' +
      `last reported ${lastState}, and may still be serving as that: ` +
      'the monitor only stopped hearing from it.',
  }
}

/**
 * Whether the monitor has stopped hearing from this member: its checks fail
 * and it has been silent for a minute (the server's `monitor_lost_member`).
 */
function monitorLostRow(entry: ClusterMemberHealthResponse): boolean {
  return (
    entry.health === 0 &&
    (entry.seconds_since_report ?? 0) >= MEMBER_SILENT_AFTER_SECONDS
  )
}

/** States in which pg_auto_failover lets a node take writes. */
function isWritableState(state: string | null | undefined): boolean {
  return isPrimaryState(state) || state === 'wait_primary'
}

/** The monitor heard from this node recently and its check passes. */
function isFreshRow(entry: ClusterMemberHealthResponse): boolean {
  return (
    (entry.health ?? 1) === 1 &&
    (entry.seconds_since_report ?? 0) < KEEPER_SILENT_AFTER_SECONDS
  )
}

/**
 * The node the monitor now treats as the primary in place of `entry`: a
 * stale row still claiming a writable state (pg_auto_failover keeps a lost
 * node's last report) while exactly one other, fresh row is a writer.
 * Mirrors the server's removal gate, so a former primary is removable
 * exactly when the server allows it.
 */
function replacingPrimary(
  entry: ClusterMemberHealthResponse,
  report: ClusterHealthReportResponse
): string | undefined {
  if (!isWritableState(entry.reported_state) || isFreshRow(entry)) {
    return undefined
  }
  const writers = report.members.filter(
    (candidate) =>
      candidate.nodename !== entry.nodename &&
      isFreshRow(candidate) &&
      isWritableState(candidate.reported_state)
  )
  return writers.length === 1 ? writers[0].nodename : undefined
}

type NodeState = {
  id: number
  status: string
  last_heartbeat?: string | null
}

/** The server's staleness window (`LOST_NODE_RECOVERY_HEARTBEAT_SECS`). */
const NODE_HEARTBEAT_STALE_MS = 90_000

/** Statuses an operator sets to move work off a node. */
const DRAIN_STATUSES = new Set(['draining', 'drained'])
type QuorumMember = Pick<
  ServiceMemberInfo,
  'id' | 'role' | 'status' | 'node_id'
>
type RemovalMember = QuorumMember &
  Pick<ServiceMemberInfo, 'container_name' | 'ordinal'>

/**
 * The monitor name of the sole fresh writer the monitor reports, as the
 * server's `healthy_writable_primary_nodename`: nothing while the monitor
 * cannot be read or more than one row claims to take writes.
 */
function confirmedWriter(
  report: ClusterHealthReportResponse | undefined
): string | undefined {
  if (!report || report.monitor_error) return undefined
  const writers = report.members.filter(
    (entry) => isFreshRow(entry) && isWritableState(entry.reported_state)
  )
  return writers.length === 1 ? writers[0].nodename : undefined
}

/**
 * Whether `member` runs on a node the server counts as lost: one that is
 * offline, no longer exists, or is draining or drained and silent (no
 * heartbeat within the staleness window; draining changes where work
 * goes, not whether the node answers). The server decides from the node,
 * not from the member's `unreachable` mark (which lags a returning node by
 * a health tick); without the node list (still loading, or no access to
 * it) the mark is the best signal.
 */
export function memberOnLostNode(
  member: QuorumMember,
  nodes: ReadonlyArray<NodeState> | undefined,
  now: number = Date.now()
): boolean {
  if (member.node_id == null) return false
  if (!nodes) return member.status === 'unreachable'
  const node = nodes.find((candidate) => candidate.id === member.node_id)
  if (!node || node.status === 'offline') return true
  if (!DRAIN_STATUSES.has(node.status)) return false
  const heartbeat = node.last_heartbeat ? Date.parse(node.last_heartbeat) : NaN
  return Number.isNaN(heartbeat) || now - heartbeat > NODE_HEARTBEAT_STALE_MS
}

/**
 * The one rule, shared with the server (`lost_with_its_node`), for whether
 * a data member is lost with its node: its node failed over (offline past
 * the grace period, its members marked `unreachable`) and the monitor does
 * not vouch for it with a fresh, healthy row (`entry`). A worker whose
 * agent stopped reporting while its PostgreSQL keeps serving does not make
 * its member lost.
 */
export function memberLostWithItsNode(
  member: QuorumMember,
  nodes: ReadonlyArray<NodeState> | undefined,
  entry: ClusterMemberHealthResponse | undefined
): boolean {
  const vouched = entry !== undefined && isFreshRow(entry)
  return (
    member.status === 'unreachable' &&
    memberOnLostNode(member, nodes) &&
    !vouched
  )
}

/**
 * Whether `member` protects nothing, as the server's `in_quorum` says: its
 * node failed over (lost, and its members marked `unreachable` by the node
 * failover) while a readable monitor does not vouch for it (a fresh,
 * healthy row), or a
 * readable monitor (`report`) has stopped hearing from it for a minute or
 * no longer lists it. Missed heartbeats alone never count.
 */
function outOfQuorum(
  member: RemovalMember,
  nodes: ReadonlyArray<NodeState> | undefined,
  report: ClusterHealthReportResponse | undefined
): boolean {
  const readable = report !== undefined && !report.monitor_error
  const entry = readable
    ? report.members.find((candidate) =>
        isMemberNode(candidate.nodename, member)
      )
    : undefined
  if (memberLostWithItsNode(member, nodes, entry)) return true
  return readable && (!entry || monitorLostRow(entry))
}

/**
 * Whether peer `member` counts towards the two data members a removal
 * must leave, as on the server: it is in quorum (see `outOfQuorum`) and,
 * with the monitor answered, the monitor vouches for it (a fresh, healthy
 * row). A peer the monitor sees failing does not count, even before it is
 * lost.
 */
function protectsCluster(
  member: RemovalMember,
  nodes: ReadonlyArray<NodeState> | undefined,
  report: ClusterHealthReportResponse | undefined
): boolean {
  if (outOfQuorum(member, nodes, report)) return false
  if (report === undefined || report.monitor_error) return true
  const entry = report.members.find((candidate) =>
    isMemberNode(candidate.nodename, member)
  )
  return entry !== undefined && isFreshRow(entry)
}

/**
 * Whether removing `member` would leave the cluster without HA, as the
 * server decides it: two data members are needed, and neither members
 * already being removed nor members that protect nothing (see
 * `outOfQuorum`) count. A member that protects nothing itself may go as
 * long as one data member stays: its node failed over and the monitor
 * (`health`, unless its last refresh failed) confirms that another data
 * member is the sole writer, or the monitor answered and counts it out
 * (dropping it is what lets a failover waiting on it finish). With the
 * monitor unreadable and no such writer, the usual floor applies. A member
 * already being removed was admitted before, so retrying its removal is
 * never refused, as on the server.
 */
export function memberRemovalBreaksQuorum(
  member: RemovalMember,
  members: ReadonlyArray<RemovalMember>,
  nodes: ReadonlyArray<NodeState> | undefined,
  health: ClusterHealthInput | undefined
): boolean {
  if (member.role === 'monitor' || member.status === 'removing') return false
  // A failed refresh keeps the last report, whose rows then never age:
  // it confirms nothing, as for the member badges.
  const report = health?.failed ? undefined : health?.report
  const counted = members.filter(
    (candidate) =>
      candidate.role !== 'monitor' &&
      (candidate.id === member.id ||
        (candidate.status !== 'removing' &&
          protectsCluster(candidate, nodes, report)))
  )
  const writer = confirmedWriter(report)
  // As on the server, only a member whose node failed over (marked
  // `unreachable`) may lean on a replacement.
  const readable = report !== undefined && !report.monitor_error
  const ownEntry = readable
    ? report.members.find((candidate) =>
        isMemberNode(candidate.nodename, member)
      )
    : undefined
  const replaced =
    memberLostWithItsNode(member, nodes, ownEntry) &&
    writer !== undefined &&
    counted.some(
      (candidate) =>
        candidate.id !== member.id && isMemberNode(writer, candidate)
    )
  const protectsNothing =
    replaced || (readable && outOfQuorum(member, nodes, report))
  return protectsNothing ? counted.length < 2 : counted.length <= 2
}

function roleFromState(state: string): MemberBadge {
  return isPrimaryState(state)
    ? { label: 'primary', variant: 'default' }
    : { label: 'replica', variant: 'secondary' }
}

const UNKNOWN_ROLE: MemberBadge = {
  label: 'unknown role',
  variant: 'outline',
}

export function describeClusterMember(
  member: Member,
  health: ClusterHealthInput
): MemberPresentation {
  const report = health.report
  const monitorError = report?.monitor_error ?? undefined
  const monitorAnswered = report !== undefined && !monitorError
  const containerRunning = member.status === 'running'

  if (member.role === 'monitor') {
    let status = containerStatus(member.status)
    if (containerRunning && health.failed) {
      status = {
        label: 'Unknown',
        variant: 'secondary',
        title: 'The cluster health check failed',
      }
    } else if (containerRunning && monitorError) {
      status = {
        label: 'Unreachable',
        variant: 'destructive',
        title: `The container runs, but the monitor does not answer: ${monitorError}`,
      }
    }
    return {
      role: { label: 'monitor', variant: 'secondary' },
      status,
      registered: undefined,
      isPrimary: false,
      lost: false,
      confirmedNotPrimary: false,
    }
  }

  // Lost with its node: never shown as what it last reported, whether or
  // not the monitor still lists it (F-ui-4).
  if (member.live_state === LOST_LIVE_STATE) {
    return {
      role: LOST_ROLE,
      status: LOST_STATUS,
      registered: undefined,
      isPrimary: false,
      lost: true,
      confirmedNotPrimary: true,
    }
  }

  // A failed request may leave the last report in place: it is stale, so
  // nothing in it is shown as current.
  if (health.failed || monitorError) {
    const reason = health.failed
      ? 'The cluster health check failed'
      : `The monitor does not answer: ${monitorError}`
    return {
      role: { ...UNKNOWN_ROLE, title: reason },
      status: containerRunning
        ? { label: 'Unknown', variant: 'secondary', title: reason }
        : containerStatus(member.status),
      registered: undefined,
      isPrimary: false,
      lost: false,
      confirmedNotPrimary: false,
    }
  }

  const entry = report?.members.find((candidate) =>
    isMemberNode(candidate.nodename, member)
  )

  const replacedBy =
    entry && report ? replacingPrimary(entry, report) : undefined
  if (entry && replacedBy) {
    return {
      role: {
        label: 'former primary',
        variant: 'outline',
        title: `The monitor promoted ${replacedBy}; this node has not reported since`,
      },
      status: containerRunning
        ? BUCKET_STATUS[bucketMemberHealth(entry)]
        : containerStatus(member.status),
      registered: true,
      isPrimary: false,
      lost: monitorLostRow(entry),
      confirmedNotPrimary: true,
    }
  }

  if (entry) {
    // A member the monitor's checks fail, or whose keeper went silent,
    // keeps reporting what it last was: in a total outage up to every
    // member reads `primary`. It is not shown serving as anything now.
    const silentFor = entry.seconds_since_report ?? 0
    if (entry.health === 0 || silentFor >= KEEPER_SILENT_AFTER_SECONDS) {
      // Silent and failing for a minute: the server counts it lost too.
      const lost = monitorLostRow(entry)
      return {
        role: unreachableRole(entry.reported_state),
        // A container that is not running says so; the monitor's silence
        // is the news only while it runs.
        status: containerRunning
          ? BUCKET_STATUS.unreachable
          : containerStatus(member.status),
        registered: true,
        isPrimary: false,
        lost,
        // Silence alone does not lift the primary's protection, as on the
        // server: a member that last reported a primary state may still be
        // the writer (cut off from the monitor only) until its node fails
        // over (`live_state` lost, above) or the monitor names another
        // writer (a former primary, above). The server refuses its removal.
        confirmedNotPrimary: !isWritableState(entry.reported_state),
      }
    }
    // Marked `unreachable` by a node failover, yet the monitor vouches for
    // it (fresh, healthy): its worker's agent went silent while PostgreSQL
    // serves, so it is shown as what it is, not "Node lost"
    // (`memberLostWithItsNode`).
    const servingDespiteMark =
      member.status === 'unreachable' && isFreshRow(entry)
    return {
      role: roleFromState(entry.reported_state),
      status:
        containerRunning || servingDespiteMark
          ? BUCKET_STATUS[bucketMemberHealth(entry)]
          : containerStatus(member.status),
      registered: true,
      isPrimary: isPrimaryState(entry.reported_state),
      lost: false,
      confirmedNotPrimary: !isPrimaryState(entry.reported_state),
    }
  }

  if (monitorAnswered) {
    return {
      role: {
        ...UNKNOWN_ROLE,
        title: 'The monitor has no record of this node',
      },
      status: containerRunning
        ? {
            label: 'Not registered',
            variant: 'destructive',
            title:
              'The container runs, but this node has not registered with the ' +
              'pg_auto_failover monitor. Check its logs for connection errors ' +
              'to the monitor.',
          }
        : containerStatus(member.status),
      registered: false,
      isPrimary: false,
      lost: false,
      confirmedNotPrimary: true,
    }
  }

  // The monitor has not been asked yet: use what the member list carries.
  if (member.live_state === UNREACHABLE_LIVE_STATE) {
    return {
      role: unreachableRole('another state'),
      status: BUCKET_STATUS.unreachable,
      registered: true,
      isPrimary: false,
      lost: false,
      // A silent writer reads `unreachable` too, and the server still
      // protects it as the primary: wait for the monitor's answer.
      confirmedNotPrimary: false,
    }
  }
  if (member.live_state) {
    return {
      role: roleFromState(member.live_state),
      status: containerStatus(member.status),
      registered: true,
      isPrimary: isPrimaryState(member.live_state),
      lost: false,
      confirmedNotPrimary: !isPrimaryState(member.live_state),
    }
  }
  return {
    role: UNKNOWN_ROLE,
    status: containerStatus(member.status),
    registered: undefined,
    isPrimary: false,
    lost: false,
    confirmedNotPrimary: false,
  }
}

/**
 * Whether the monitor answered and no member it reaches can take a write:
 * every linked app's writes fail, whatever the service's own status says
 * (F-ui-4). An answer listing no member at all has no writer either.
 * `false` while the current answer is unknown: no report, a monitor error,
 * or a failed request whose last report may be stale. A row of one of
 * `members` the server reports lost never counts as a writer.
 */
export function clusterHasNoWritablePrimary(
  health: ClusterHealthInput,
  members: ReadonlyArray<
    Pick<Member, 'container_name' | 'ordinal' | 'live_state'>
  > = []
): boolean {
  const report = health.report
  if (!report || report.monitor_error || health.failed) {
    return false
  }
  // A member the server reports lost is no writer, whatever its row says,
  // under its container name or its legacy `node-N` name.
  const lost = members.filter((member) => member.live_state === LOST_LIVE_STATE)
  return !report.members.some(
    (member) =>
      !lost.some((candidate) => isMemberNode(member.nodename, candidate)) &&
      member.health !== 0 &&
      (member.seconds_since_report ?? 0) < KEEPER_SILENT_AFTER_SECONDS &&
      WRITABLE_STATES.includes(member.reported_state)
  )
}

/**
 * Whether to offer Promote for a data member: running, registered with the
 * monitor, confirmed not the primary (one that may still be the writer is
 * refused by the server, which still protects it), and not lost.
 */
export function canOfferPromote(
  member: Pick<ServiceMemberInfo, 'role' | 'status'>,
  presentation: MemberPresentation,
  serviceStatus: string
): boolean {
  return (
    member.role !== 'monitor' &&
    member.status === 'running' &&
    serviceStatus === 'running' &&
    presentation.registered === true &&
    presentation.confirmedNotPrimary &&
    !presentation.lost
  )
}

/**
 * Why a cluster whose record says `running` is not fully up: the names of
 * its members whose container is not running, or `undefined` when there is
 * nothing to say. The record's `status` is what the operator asked for
 * (Start/Stop act on it); this is what its containers are doing.
 */
export function clusterDownMembers(
  serviceStatus: string,
  members: ReadonlyArray<Pick<ServiceMemberInfo, 'status' | 'container_name'>>
): string[] | undefined {
  if (serviceStatus !== 'running') return undefined
  const down = members
    .filter((member) => member.status === EXITED_MEMBER_STATUS)
    .map((member) => member.container_name)
  return down.length > 0 ? down : undefined
}
