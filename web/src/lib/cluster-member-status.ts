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

/** States in which pg_auto_failover lets a node take writes. */
function isWritableState(state: string | null | undefined): boolean {
  return isPrimaryState(state) || state === 'wait_primary'
}

const STALE_REPORT_SECONDS = 30

/** The monitor heard from this node recently and its check passes. */
function isFreshRow(entry: ClusterMemberHealthResponse): boolean {
  return (
    (entry.health ?? 1) === 1 &&
    (entry.seconds_since_report ?? 0) < STALE_REPORT_SECONDS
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
 * Whether removing `member` would leave the cluster without HA, as the
 * server decides it: two data members are needed and members already being
 * removed do not count. A member on a lost node, which protects nothing,
 * may go as long as one data member stays, but only once the monitor
 * (`health`, unless its last refresh failed) confirms that another data
 * member, not itself being removed, is the sole writer: with the monitor unreadable, or no such writer, the
 * usual floor applies. A member already being removed was admitted before,
 * so retrying its removal is never refused, as on the server.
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
      (candidate.id === member.id || candidate.status !== 'removing')
  )
  const writer = confirmedWriter(report)
  const replaced =
    writer !== undefined &&
    counted.some(
      (candidate) =>
        candidate.id !== member.id && isMemberNode(writer, candidate)
    )
  return memberOnLostNode(member, nodes) && replaced
    ? counted.length < 2
    : counted.length <= 2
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
      confirmedNotPrimary: false,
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
      confirmedNotPrimary: true,
    }
  }

  if (entry) {
    return {
      role: roleFromState(entry.reported_state),
      status: containerRunning
        ? BUCKET_STATUS[bucketMemberHealth(entry)]
        : containerStatus(member.status),
      registered: true,
      isPrimary: isPrimaryState(entry.reported_state),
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
      confirmedNotPrimary: true,
    }
  }

  // The monitor has not been asked yet: use what the member list carries.
  if (member.live_state) {
    return {
      role: roleFromState(member.live_state),
      status: containerStatus(member.status),
      registered: true,
      isPrimary: isPrimaryState(member.live_state),
      confirmedNotPrimary: !isPrimaryState(member.live_state),
    }
  }
  return {
    role: UNKNOWN_ROLE,
    status: containerStatus(member.status),
    registered: undefined,
    isPrimary: false,
    confirmedNotPrimary: false,
  }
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
