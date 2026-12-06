// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import type {
  ClusterHealthReportResponse,
  ClusterMemberHealthResponse,
} from '@/api/client'

import {
  clusterDownMembers,
  describeClusterMember,
  memberOnLostNode,
  memberRemovalBreaksQuorum,
} from './cluster-member-status'

const monitor = {
  role: 'monitor',
  status: 'running',
  container_name: 'postgres-orders-monitor',
  live_state: null,
  ordinal: 0,
}
const dataNode = (ordinal: number, status = 'running') => ({
  role: 'replica',
  status,
  container_name: `postgres-orders-${ordinal}`,
  live_state: null,
  ordinal,
})

function nodeHealth(
  nodename: string,
  overrides: Partial<ClusterMemberHealthResponse> = {}
): ClusterMemberHealthResponse {
  return {
    candidate_priority: 50,
    goal_state: 'secondary',
    health: 1,
    nodehost: nodename,
    nodename,
    nodeport: 6011,
    replication_quorum: true,
    reported_state: 'secondary',
    seconds_since_report: 2,
    ...overrides,
  }
}

function report(
  members: ClusterMemberHealthResponse[],
  monitorError?: string
): ClusterHealthReportResponse {
  return {
    checked_at: '2026-12-04T13:50:00Z',
    members,
    monitor_error: monitorError ?? null,
    monitor_response_ms: 3,
    protection: { state: 'not_protected', detail: 'Not protected' },
  }
}

test('a running container the monitor has never heard of is not registered, with no role', () => {
  const view = describeClusterMember(dataNode(1), { report: report([]) })
  expect(view.status.label).toBe('Not registered')
  expect(view.status.variant).toBe('destructive')
  expect(view.status.title).toContain('has not registered')
  expect(view.role.label).toBe('unknown role')
  expect(view.registered).toBe(false)
  expect(view.isPrimary).toBe(false)
})

test('a registered member shows the role and health the monitor reports', () => {
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', { reported_state: 'primary' }),
      nodeHealth('postgres-orders-2', { reported_state: 'catchingup' }),
    ]),
  }
  const primary = describeClusterMember(dataNode(1), health)
  expect(primary.role.label).toBe('primary')
  expect(primary.status.label).toBe('Healthy')
  expect(primary.isPrimary).toBe(true)
  expect(primary.registered).toBe(true)

  const standby = describeClusterMember(dataNode(2), health)
  expect(standby.role.label).toBe('replica')
  expect(standby.status.label).toBe('Degraded')
  expect(standby.isPrimary).toBe(false)
})

test('a member of an older cluster, registered as node-{ordinal}, is recognised', () => {
  const view = describeClusterMember(dataNode(2), {
    report: report([nodeHealth('node-2', { reported_state: 'secondary' })]),
  })
  expect(view.registered).toBe(true)
  expect(view.role.label).toBe('replica')
  expect(view.status.label).toBe('Healthy')

  const other = describeClusterMember(dataNode(1), {
    report: report([nodeHealth('node-2')]),
  })
  expect(other.registered).toBe(false)
})

test('a registered member the monitor stopped hearing from is unreachable', () => {
  const view = describeClusterMember(dataNode(1), {
    report: report([
      nodeHealth('postgres-orders-1', { seconds_since_report: 120 }),
    ]),
  })
  expect(view.status.label).toBe('Unreachable')
  expect(view.status.variant).toBe('destructive')
})

test('when the monitor does not answer, a member is unknown rather than a replica', () => {
  const health = { report: report([], 'connection refused') }
  const view = describeClusterMember(dataNode(1), health)
  expect(view.role.label).toBe('unknown role')
  expect(view.status.label).toBe('Unknown')
  expect(view.status.title).toContain('connection refused')
  expect(view.registered).toBeUndefined()

  const monitorView = describeClusterMember(monitor, health)
  expect(monitorView.role.label).toBe('monitor')
  expect(monitorView.status.label).toBe('Unreachable')
})

test('a failed refetch after a good report shows unknown, not the stale report', () => {
  const stale = report([nodeHealth('postgres-orders-1')])
  const view = describeClusterMember(dataNode(1), {
    report: stale,
    failed: true,
  })
  expect(view.status.label).toBe('Unknown')
  expect(view.role.label).toBe('unknown role')
  expect(view.registered).toBeUndefined()

  const empty = describeClusterMember(dataNode(2), {
    report: report([]),
    failed: true,
  })
  expect(empty.status.label).toBe('Unknown')

  const stopped = describeClusterMember(dataNode(1, 'failed'), {
    report: stale,
    failed: true,
  })
  expect(stopped.status.label).toBe('failed')

  const monitorView = describeClusterMember(monitor, {
    report: report([]),
    failed: true,
  })
  expect(monitorView.status.label).toBe('Unknown')
})

test('a failed health request is unknown, not running', () => {
  const view = describeClusterMember(dataNode(1), { failed: true })
  expect(view.status.label).toBe('Unknown')
  expect(view.role.label).toBe('unknown role')
})

test('a container that is not running shows its own state', () => {
  const view = describeClusterMember(dataNode(1, 'creating'), {
    report: report([]),
  })
  expect(view.status.label).toBe('creating')
  expect(view.status.variant).toBe('outline')

  const failed = describeClusterMember(dataNode(1, 'failed'), {
    report: report([nodeHealth('postgres-orders-1')]),
  })
  expect(failed.status.label).toBe('failed')
  expect(failed.status.variant).toBe('destructive')
})

test('before the monitor is asked, the live state on the member is used', () => {
  const view = describeClusterMember(
    { ...dataNode(1), live_state: 'primary' },
    {}
  )
  expect(view.role.label).toBe('primary')
  expect(view.isPrimary).toBe(true)
  expect(view.status.label).toBe('running')

  const unknown = describeClusterMember(dataNode(2), {})
  expect(unknown.role.label).toBe('unknown role')
})

test('a reachable monitor shows the monitor as running', () => {
  const view = describeClusterMember(monitor, { report: report([]) })
  expect(view.role.label).toBe('monitor')
  expect(view.status.label).toBe('running')
})

test('only a member a current answer says is not the primary can be removed', () => {
  const fresh = report([
    nodeHealth('postgres-orders-1', { reported_state: 'primary' }),
    nodeHealth('postgres-orders-2', { reported_state: 'secondary' }),
  ])
  expect(
    describeClusterMember(dataNode(1), { report: fresh }).confirmedNotPrimary
  ).toBe(false)
  expect(
    describeClusterMember(dataNode(2), { report: fresh }).confirmedNotPrimary
  ).toBe(true)
  // The monitor answered without it: never registered, so not the primary.
  expect(
    describeClusterMember(dataNode(3), { report: fresh }).confirmedNotPrimary
  ).toBe(true)

  // Unknown: the refetch failed, the monitor does not answer, or nothing
  // is known yet.
  expect(
    describeClusterMember(dataNode(2), { report: fresh, failed: true })
      .confirmedNotPrimary
  ).toBe(false)
  expect(
    describeClusterMember(dataNode(2), {
      report: report([], 'connection refused'),
    }).confirmedNotPrimary
  ).toBe(false)
  expect(describeClusterMember(dataNode(2), {}).confirmedNotPrimary).toBe(false)

  // Before the monitor is asked, the live state decides.
  expect(
    describeClusterMember({ ...dataNode(2), live_state: 'secondary' }, {})
      .confirmedNotPrimary
  ).toBe(true)
  expect(
    describeClusterMember({ ...dataNode(1), live_state: 'primary' }, {})
      .confirmedNotPrimary
  ).toBe(false)
})

// A worker with the primary was lost: the monitor promoted the standby, but
// keeps the dead node's last `primary` report. Only one member is the
// primary, and the former one can be removed.
test('a former primary the monitor replaced is not shown as primary and is removable', () => {
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        goal_state: 'demoted',
        health: 0,
        seconds_since_report: 600,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'wait_primary' }),
    ]),
  }
  const former = describeClusterMember(dataNode(1, 'unreachable'), health)
  expect(former.role.label).toBe('former primary')
  expect(former.role.title).toContain('postgres-orders-2')
  expect(former.isPrimary).toBe(false)
  expect(former.confirmedNotPrimary).toBe(true)
  expect(former.status.label).toBe('Node lost')
  expect(former.status.variant).toBe('destructive')
})

test('a stale primary with no replacement stays the primary', () => {
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        health: 0,
        seconds_since_report: 600,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'secondary' }),
    ]),
  }
  const view = describeClusterMember(dataNode(1), health)
  expect(view.role.label).toBe('primary')
  expect(view.isPrimary).toBe(true)
  expect(view.confirmedNotPrimary).toBe(false)
})

// Regression: a monitor whose container could not start after a reboot
// read "running" for as long as nobody looked at the cluster health.
test('an exited monitor is shown down, not running', () => {
  const view = describeClusterMember(
    { ...monitor, status: 'exited' },
    { report: report([], 'connection refused') }
  )
  expect(view.status.label).toBe('Exited')
  expect(view.status.variant).toBe('destructive')
  expect(view.status.title).toContain('Temps starts it')
})

test('an exited data node is shown down even when the monitor still lists it', () => {
  const view = describeClusterMember(dataNode(1, 'exited'), {
    report: report([nodeHealth('postgres-orders-1')]),
  })
  expect(view.status.label).toBe('Exited')
  expect(view.status.variant).toBe('destructive')
})

test('a running cluster with an exited member names it as down', () => {
  expect(
    clusterDownMembers('running', [
      { ...monitor, status: 'exited' },
      dataNode(1),
    ])
  ).toEqual(['postgres-orders-monitor'])
  expect(clusterDownMembers('running', [monitor, dataNode(1)])).toBeUndefined()
  // A stopped cluster is what the operator asked for: nothing is "down".
  expect(
    clusterDownMembers('stopped', [{ ...monitor, status: 'exited' }])
  ).toBeUndefined()
})

// CodeRabbit on #2287: the server treats a stale `wait_primary` row as a
// superseded writer too; the console showed it as a replica.
test('a stale wait_primary the monitor replaced is a former primary', () => {
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'wait_primary',
        goal_state: 'demoted',
        health: 0,
        seconds_since_report: 600,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
    ]),
  }
  const former = describeClusterMember(dataNode(1, 'unreachable'), health)
  expect(former.role.label).toBe('former primary')
  expect(former.isPrimary).toBe(false)
  expect(former.confirmedNotPrimary).toBe(true)
})

const onNode = (id: number, nodeId: number, status = 'running') => ({
  id,
  role: 'replica',
  status,
  node_id: nodeId,
  container_name: `postgres-orders-${id}`,
  ordinal: id,
})

// CodeRabbit on #2287: the server judges a lost member by its node, not by
// the member's `unreachable` mark, which lags.
test('a member is lost when its node is offline or gone, whatever its mark', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  expect(memberOnLostNode(onNode(1, 4), nodes)).toBe(true)
  expect(memberOnLostNode(onNode(1, 9), nodes)).toBe(true)
  expect(memberOnLostNode(onNode(1, 5, 'unreachable'), nodes)).toBe(false)
  // Without the node list, the member's mark is all there is.
  expect(memberOnLostNode(onNode(1, 4), undefined)).toBe(false)
  expect(memberOnLostNode(onNode(1, 4, 'unreachable'), undefined)).toBe(true)
  expect(memberOnLostNode({ ...onNode(1, 4), node_id: null }, nodes)).toBe(
    false
  )
})

test('removing a member keeps two data members, or one when its node is lost', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  const lost = onNode(1, 4)
  const live = onNode(2, 5)
  const monitorMember = {
    id: 3,
    role: 'monitor',
    status: 'running',
    container_name: 'postgres-orders-monitor',
    ordinal: 0,
  }
  const pair = [lost, live, monitorMember]
  const stale = nodeHealth('postgres-orders-1', {
    reported_state: 'primary',
    health: 0,
    seconds_since_report: 600,
  })
  const promotedLive = report([
    stale,
    nodeHealth('postgres-orders-2', { reported_state: 'wait_primary' }),
  ])
  expect(
    memberRemovalBreaksQuorum(lost, pair, nodes, { report: promotedLive })
  ).toBe(false)
  expect(
    memberRemovalBreaksQuorum(live, pair, nodes, { report: promotedLive })
  ).toBe(true)
  expect(
    memberRemovalBreaksQuorum(monitorMember, pair, nodes, {
      report: promotedLive,
    })
  ).toBe(false)
  // A member already being removed does not count toward what is left,
  // and cannot be the replacement either.
  expect(
    memberRemovalBreaksQuorum(
      lost,
      [lost, { ...live, status: 'removing' }],
      nodes,
      { report: promotedLive }
    )
  ).toBe(true)
})

// Greptile on #2287: a draining or drained node is not marked offline when
// it goes silent, so the server judges it by its heartbeat; so does this.
test('a silent draining or drained node is lost, a heartbeating one is not', () => {
  const now = Date.parse('2026-12-06T08:00:00Z')
  const ago = (seconds: number) => new Date(now - seconds * 1000).toISOString()
  for (const status of ['draining', 'drained']) {
    const at = (last_heartbeat: string | null) => [
      { id: 4, status, last_heartbeat },
    ]
    expect(memberOnLostNode(onNode(1, 4), at(ago(91)), now)).toBe(true)
    expect(memberOnLostNode(onNode(1, 4), at(null), now)).toBe(true)
    expect(memberOnLostNode(onNode(1, 4), at(ago(5)), now)).toBe(false)
  }
  expect(
    memberOnLostNode(
      onNode(1, 4),
      [{ id: 4, status: 'active', last_heartbeat: ago(600) }],
      now
    )
  ).toBe(false)
})

// CodeRabbit on #2287: after a failed refresh the query keeps the last
// report, whose rows never age; it must not confirm a replacement.
test('a report a failed refresh left in place confirms no replacement', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  const lost = onNode(1, 4)
  const pair = [lost, onNode(2, 5)]
  const promoted = report([
    nodeHealth('postgres-orders-1', {
      reported_state: 'primary',
      health: 0,
      seconds_since_report: 600,
    }),
    nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
  ])
  expect(
    memberRemovalBreaksQuorum(lost, pair, nodes, { report: promoted })
  ).toBe(false)
  expect(
    memberRemovalBreaksQuorum(lost, pair, nodes, {
      report: promoted,
      failed: true,
    })
  ).toBe(true)
})

// CodeRabbit on #2287: the server finishes a removal it admitted before
// without counting again, so the console keeps offering the retry.
test('a member already being removed can always be removed again', () => {
  const nodes = [{ id: 5, status: 'active' }]
  const removing = onNode(1, 5, 'removing')
  const members = [removing, onNode(2, 5, 'removing'), onNode(3, 5)]
  expect(memberRemovalBreaksQuorum(removing, members, nodes, undefined)).toBe(
    false
  )
  expect(memberRemovalBreaksQuorum(members[2], members, nodes, undefined)).toBe(
    true
  )
})

// CodeRabbit on #2287: the server lowers the floor for a lost member only
// once a readable monitor confirms another tracked data member as the sole
// writer; the console must not offer a removal the server refuses.
test('a lost member keeps the usual floor until another member is confirmed as the writer', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  const lost = onNode(1, 4)
  const pair = [lost, onNode(2, 5)]
  const stale = nodeHealth('postgres-orders-1', {
    reported_state: 'primary',
    health: 0,
    seconds_since_report: 600,
  })
  for (const [why, health] of [
    ['no report yet', undefined],
    ['the monitor cannot be read', report([], 'connection refused')],
    ['no other writer', report([stale, nodeHealth('postgres-orders-2')])],
    [
      'the writer is not a member Temps tracks',
      report([
        stale,
        nodeHealth('postgres-untracked-9', { reported_state: 'primary' }),
      ]),
    ],
  ] as const) {
    expect([
      why,
      memberRemovalBreaksQuorum(lost, pair, nodes, { report: health }),
    ]).toEqual([why, true])
  }
  // Known to the monitor by its legacy name.
  expect(
    memberRemovalBreaksQuorum(lost, pair, nodes, {
      report: report([
        stale,
        nodeHealth('node-2', { reported_state: 'primary' }),
      ]),
    })
  ).toBe(false)
})
