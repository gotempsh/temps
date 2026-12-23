// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'

import type {
  ClusterHealthReportResponse,
  ClusterMemberHealthResponse,
} from '@/api/client'

import {
  clusterDownMembers,
  canOfferPromote,
  clusterHasNoWritablePrimary,
  describeClusterMember,
  memberLostWithItsNode,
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

// F-ui-4: with no replacement it is no "former primary", but nor is it
// shown as the primary: the monitor has not heard from it for minutes.
test('a stale primary with no replacement is unreachable, not the primary', () => {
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
  expect(view.role.label).toBe('unknown role')
  expect(view.role.title).toContain('last reported primary')
  expect(view.isPrimary).toBe(false)
  // Silent and failing for ten minutes: lost, as the server counts it, yet
  // still protected as the primary until replaced or its node fails over.
  expect(view.lost).toBe(true)
  expect(view.confirmedNotPrimary).toBe(false)
  expect(clusterHasNoWritablePrimary(health)).toBe(true)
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

test('in a total outage no dead member is shown as primary (F-ui-4)', () => {
  const outage = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        health: 0,
        seconds_since_report: 400,
      }),
      nodeHealth('postgres-orders-2', {
        reported_state: 'primary',
        health: 0,
        seconds_since_report: 20,
      }),
    ]),
  }
  for (const ordinal of [1, 2]) {
    const view = describeClusterMember(dataNode(ordinal), outage)
    expect(view.isPrimary).toBe(false)
    expect(view.role.label).toBe('unknown role')
    expect(view.role.title).toContain('last reported primary')
    expect(view.status.label).toBe('Unreachable')
  }
  // Silent for over a minute: lost, so its removal is not held back by
  // the two-member quorum; a short silence is not.
  expect(describeClusterMember(dataNode(1), outage).lost).toBe(true)
  expect(describeClusterMember(dataNode(2), outage).lost).toBe(false)
  expect(clusterHasNoWritablePrimary(outage)).toBe(true)
})

test('a member lost with its node reads lost, listed by the monitor or not', () => {
  const lost = { ...dataNode(1), live_state: 'lost' }
  for (const health of [
    {
      report: report([
        nodeHealth('postgres-orders-1', { reported_state: 'primary' }),
      ]),
    },
    { report: report([]) },
    {},
  ]) {
    const view = describeClusterMember(lost, health)
    expect(view.role.label).toBe('lost')
    expect(view.status.label).toBe('Lost')
    expect(view.isPrimary).toBe(false)
    expect(view.lost).toBe(true)
    expect(view.confirmedNotPrimary).toBe(true)
  }
})

test('a cluster has a writable primary while one reachable member can take writes', () => {
  expect(
    clusterHasNoWritablePrimary({
      report: report([
        nodeHealth('postgres-orders-1', {
          reported_state: 'primary',
          health: 0,
        }),
        nodeHealth('postgres-orders-2', { reported_state: 'wait_primary' }),
      ]),
    })
  ).toBe(false)
  // Not yet health-checked (-1) is not a failure.
  expect(
    clusterHasNoWritablePrimary({
      report: report([
        nodeHealth('postgres-orders-1', {
          reported_state: 'single',
          health: -1,
        }),
      ]),
    })
  ).toBe(false)
  // A member applying settings still takes writes, as on the server.
  expect(
    clusterHasNoWritablePrimary({
      report: report([
        nodeHealth('postgres-orders-1', { reported_state: 'apply_settings' }),
        nodeHealth('postgres-orders-2', { reported_state: 'secondary' }),
      ]),
    })
  ).toBe(false)
  // The monitor answered and lists no member: nobody can take a write.
  expect(clusterHasNoWritablePrimary({ report: report([]) })).toBe(true)
  // Unknown is not "none": no answer, an unreachable monitor, or a failed
  // request still holding the last, possibly stale, report.
  expect(clusterHasNoWritablePrimary({})).toBe(false)
  expect(
    clusterHasNoWritablePrimary({ report: report([], 'connection refused') })
  ).toBe(false)
  expect(
    clusterHasNoWritablePrimary({ report: report([]), failed: true })
  ).toBe(false)
})

test('a member whose keeper went silent is not shown as primary, yet stays protected until lost', () => {
  const stale = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        health: 1,
        seconds_since_report: 45,
      }),
      nodeHealth('postgres-orders-2', {
        reported_state: 'primary',
        health: 0,
        seconds_since_report: 10,
      }),
    ]),
  }
  for (const ordinal of [1, 2]) {
    const view = describeClusterMember(dataNode(ordinal), stale)
    expect(view.isPrimary).toBe(false)
    expect(view.status.label).toBe('Unreachable')
    expect(view.lost).toBe(false)
    // It may still be the writer: nothing that must not touch the primary
    // acts on it.
    expect(view.confirmedNotPrimary).toBe(false)
  }
})

test('a stale writable report is not a writer, and is never offered Promote', () => {
  const stale = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        health: 1,
        seconds_since_report: 45,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'secondary' }),
    ]),
  }
  // Its keeper has been silent past the bound: the header says so too.
  expect(clusterHasNoWritablePrimary(stale)).toBe(true)
  // Fresh, the same row is the writer.
  expect(
    clusterHasNoWritablePrimary({
      report: report([
        nodeHealth('postgres-orders-1', {
          reported_state: 'primary',
          seconds_since_report: 2,
        }),
      ]),
    })
  ).toBe(false)

  const running = { ...dataNode(1), status: 'running' }
  // It may still be the writer: no Promote, which the server refuses.
  expect(
    canOfferPromote(running, describeClusterMember(running, stale), 'running')
  ).toBe(false)
  // A confirmed standby is offered it.
  const standby = { ...dataNode(2), status: 'running' }
  expect(
    canOfferPromote(standby, describeClusterMember(standby, stale), 'running')
  ).toBe(true)
  // A lost member never is.
  const lost = { ...dataNode(2), status: 'running', live_state: 'lost' }
  expect(
    canOfferPromote(lost, describeClusterMember(lost, stale), 'running')
  ).toBe(false)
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
  const lost = onNode(1, 4, 'unreachable')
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
  const lost = onNode(1, 4, 'unreachable')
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
  const lost = onNode(1, 4, 'unreachable')
  const pair = [lost, onNode(2, 5)]
  const stale = nodeHealth('postgres-orders-1', {
    reported_state: 'primary',
    health: 0,
    seconds_since_report: 600,
  })
  for (const [why, health] of [
    ['no report yet', undefined],
    ['the monitor cannot be read', report([], 'connection refused')],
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

// F-ha-11, CodeRabbit on #2306: a dead primary the survivor's failover
// waits on goes once a readable monitor counts it out, even with no other
// writer yet; and a member that protects nothing never counts for the
// removal of another, as on the server.
test('a member the monitor counts out may go, and never counts for another', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
    { id: 6, status: 'active' },
  ]
  const lost = onNode(1, 4, 'unreachable')
  const pair = [lost, onNode(2, 5)]
  const stale = nodeHealth('postgres-orders-1', {
    reported_state: 'primary',
    health: 0,
    seconds_since_report: 600,
  })
  for (const health of [
    report([stale, nodeHealth('postgres-orders-2')]),
    report([nodeHealth('postgres-orders-2')]),
  ]) {
    expect(
      memberRemovalBreaksQuorum(lost, pair, nodes, { report: health })
    ).toBe(false)
  }

  // Three rows, one of them lost: the healthy standby must stay.
  const trio = [lost, onNode(2, 5), onNode(3, 6)]
  const listed = report([
    stale,
    nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
    nodeHealth('postgres-orders-3'),
  ])
  expect(
    memberRemovalBreaksQuorum(trio[2], trio, nodes, { report: listed })
  ).toBe(true)

  // Silent to the monitor for a minute on a node still online: out too.
  const silent = report([
    nodeHealth('postgres-orders-1', {
      reported_state: 'secondary',
      health: 0,
      seconds_since_report: 90,
    }),
    nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
    nodeHealth('postgres-orders-3'),
  ])
  const online = [onNode(1, 6), onNode(2, 5), onNode(3, 6)]
  expect(
    memberRemovalBreaksQuorum(online[2], online, nodes, { report: silent })
  ).toBe(true)
  expect(
    memberRemovalBreaksQuorum(online[0], online.slice(0, 2), nodes, {
      report: silent,
    })
  ).toBe(false)
  // A ten-second blip is not.
  const blip = report([
    nodeHealth('postgres-orders-1', {
      reported_state: 'secondary',
      health: 0,
      seconds_since_report: 10,
    }),
    nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
  ])
  expect(
    memberRemovalBreaksQuorum(online[0], online.slice(0, 2), nodes, {
      report: blip,
    })
  ).toBe(true)
})

// Greptile on #2306: an offline worker whose PostgreSQL the monitor still
// hears serving writes keeps the primary's protection, and missed
// heartbeats without a failover never count a member out.
test('a member the monitor hears writing is never counted out by its node', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  const serving = report([
    nodeHealth('postgres-orders-1', {
      reported_state: 'primary',
      seconds_since_report: 2,
    }),
    nodeHealth('postgres-orders-2'),
  ])
  const marked = onNode(1, 4, 'unreachable')
  expect(
    memberRemovalBreaksQuorum(marked, [marked, onNode(2, 5)], nodes, {
      report: serving,
    })
  ).toBe(true)
  // Offline but not failed over (no `unreachable` mark): it still counts,
  // for its own removal and for another's.
  const unmarked = onNode(1, 4)
  const silentStandby = report([
    nodeHealth('postgres-orders-1'),
    nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
  ])
  expect(
    memberRemovalBreaksQuorum(unmarked, [unmarked, onNode(2, 5)], nodes, {
      report: silentStandby,
    })
  ).toBe(true)
  const trio = [unmarked, onNode(2, 5), onNode(3, 5)]
  expect(
    memberRemovalBreaksQuorum(trio[2], trio, nodes, {
      report: report([
        nodeHealth('postgres-orders-1'),
        nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
        nodeHealth('postgres-orders-3'),
      ]),
    })
  ).toBe(false)
})

// CodeRabbit on #2306: a stopped container says so, even while the
// monitor cannot reach it; a running one reads Unreachable.
test('a stopped member the monitor cannot reach shows its container state', () => {
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'secondary',
        health: 0,
        seconds_since_report: 20,
      }),
    ]),
  }
  const exited = describeClusterMember(dataNode(1, 'exited'), health)
  expect(exited.status.label).toBe('Exited')
  expect(exited.role.label).toBe('unknown role')
  expect(describeClusterMember(dataNode(1), health).status.label).toBe(
    'Unreachable'
  )
})

// CodeRabbit on #2306: before the monitor answers, `unreachable` may be a
// silent writer the server still protects, so no Promote yet.
test('an unreachable member is not confirmed non-primary before the monitor answers', () => {
  const member = { ...dataNode(1), live_state: 'unreachable' }
  const view = describeClusterMember(member, {})
  expect(view.confirmedNotPrimary).toBe(false)
  expect(canOfferPromote(member, view, 'running')).toBe(false)
})

// CodeRabbit on #2306: a member the server reports lost is no writer,
// under either of its monitor names, even beside a fresh primary row.
test('a member reported lost never counts as the writer', () => {
  for (const nodename of ['postgres-orders-1', 'node-1']) {
    const health = {
      report: report([
        nodeHealth(nodename, { reported_state: 'primary' }),
        nodeHealth('postgres-orders-2'),
      ]),
    }
    const lost = { ...dataNode(1), live_state: 'lost' }
    expect(clusterHasNoWritablePrimary(health, [lost, dataNode(2)])).toBe(true)
    expect(
      clusterHasNoWritablePrimary(health, [dataNode(1), dataNode(2)])
    ).toBe(false)
  }
})

// CodeRabbit on #2306: silence alone does not lift the primary's
// protection, as on the server. A primary the monitor has not heard from
// for a minute is not offered Remove or Promote until the monitor names
// another writer or its node fails over.
test('a silent primary stays protected until replaced or its node fails over', () => {
  const silent = nodeHealth('postgres-orders-1', {
    reported_state: 'primary',
    health: 0,
    seconds_since_report: 90,
  })
  const alone = describeClusterMember(dataNode(1), {
    report: report([silent, nodeHealth('postgres-orders-2')]),
  })
  expect(alone.lost).toBe(true)
  expect(alone.confirmedNotPrimary).toBe(false)
  const replaced = describeClusterMember(dataNode(1), {
    report: report([
      silent,
      nodeHealth('postgres-orders-2', { reported_state: 'wait_primary' }),
    ]),
  })
  expect(replaced.confirmedNotPrimary).toBe(true)
  const failedOver = describeClusterMember(
    { ...dataNode(1), live_state: 'lost' },
    { report: report([silent, nodeHealth('postgres-orders-2')]) }
  )
  expect(failedOver.confirmedNotPrimary).toBe(true)
})

// Greptile on #2306: one predicate, as on the server. A member on a
// failed-over node that the monitor hears, fresh and healthy, counts,
// whatever its state (here applying settings) or its agent's heartbeat.
test('a fresh healthy member on a failed-over node still counts', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
  ]
  const marked = onNode(1, 4, 'unreachable')
  const trio = [marked, onNode(2, 5), onNode(3, 5)]
  const health = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'apply_settings',
        seconds_since_report: 2,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
      nodeHealth('postgres-orders-3'),
    ]),
  }
  expect(memberRemovalBreaksQuorum(trio[2], trio, nodes, health)).toBe(false)
  // Stale: no longer vouched for, it does not.
  const stale = {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'apply_settings',
        seconds_since_report: 45,
      }),
      nodeHealth('postgres-orders-2', { reported_state: 'primary' }),
      nodeHealth('postgres-orders-3'),
    ]),
  }
  expect(memberRemovalBreaksQuorum(trio[2], trio, nodes, stale)).toBe(true)
})

// Greptile on #2306: a worker whose agent stopped reporting has its member
// marked `unreachable` by the node failover, but while the monitor hears
// its PostgreSQL (healthy, reported within 30s) it serves. One rule, as on
// the server: lost only when the node failed over and the monitor does not
// vouch for it.
test('a member the monitor hears serving is not lost while its agent is silent', () => {
  const nodes = [
    { id: 4, status: 'offline' },
    { id: 5, status: 'active' },
    { id: 6, status: 'active' },
  ]
  const silentAgent = onNode(1, 4, 'unreachable')
  const fresh = nodeHealth('postgres-orders-1', { reported_state: 'primary' })
  expect(memberLostWithItsNode(silentAgent, nodes, fresh)).toBe(false)
  for (const stale of [
    { health: 0, seconds_since_report: 2 },
    { health: 1, seconds_since_report: 45 },
    { health: -1, seconds_since_report: 2 },
  ]) {
    const row = nodeHealth('postgres-orders-1', stale)
    expect(memberLostWithItsNode(silentAgent, nodes, row)).toBe(true)
  }
  expect(memberLostWithItsNode(silentAgent, nodes, undefined)).toBe(true)
  // A node that is up never makes its member lost, whatever its mark.
  expect(
    memberLostWithItsNode(onNode(2, 5, 'unreachable'), nodes, undefined)
  ).toBe(false)

  // Its badge says what the monitor hears, not "Node lost".
  const view = describeClusterMember(
    { ...dataNode(1, 'unreachable'), live_state: 'primary' },
    { report: report([fresh]) }
  )
  expect(view.status.label).toBe('Healthy')
  expect(view.lost).toBe(false)
  expect(view.isPrimary).toBe(true)

  // It counts for the quorum: with it serving as the primary and two
  // healthy standbys, removing a standby is allowed.
  const members = [silentAgent, onNode(2, 5), onNode(3, 6)]
  const health = {
    report: report([
      fresh,
      nodeHealth('postgres-orders-2'),
      nodeHealth('postgres-orders-3'),
    ]),
  }
  expect(memberRemovalBreaksQuorum(members[1], members, nodes, health)).toBe(
    false
  )
  // Once the monitor stops hearing it, it no longer counts.
  const silent = {
    report: report([
      nodeHealth('postgres-orders-1', { health: 0, seconds_since_report: 2 }),
      nodeHealth('postgres-orders-2'),
      nodeHealth('postgres-orders-3'),
    ]),
  }
  expect(memberRemovalBreaksQuorum(members[1], members, nodes, silent)).toBe(
    true
  )
})

// Greptile on #2306: as on the server, a peer counts only while the monitor
// vouches for it; one whose check just started failing does not, even
// before it is lost.
test('a peer the monitor sees failing does not count for a removal', () => {
  const nodes = [
    { id: 4, status: 'active' },
    { id: 5, status: 'active' },
    { id: 6, status: 'active' },
  ]
  const members = [onNode(1, 4), onNode(2, 5), onNode(3, 6)]
  const rows = (third: Partial<ClusterMemberHealthResponse>) => ({
    report: report([
      nodeHealth('postgres-orders-1', { reported_state: 'primary' }),
      nodeHealth('postgres-orders-2'),
      nodeHealth('postgres-orders-3', third),
    ]),
  })
  expect(memberRemovalBreaksQuorum(members[1], members, nodes, rows({}))).toBe(
    false
  )
  expect(
    memberRemovalBreaksQuorum(members[1], members, nodes, rows({ health: 0 }))
  ).toBe(true)
  // With the monitor unreadable, the usual floor counts every member.
  expect(
    memberRemovalBreaksQuorum(members[1], members, nodes, {
      report: report([], 'connection refused'),
    })
  ).toBe(false)
})

// CodeRabbit on #2306: a writer the monitor stopped hearing from may still
// take writes; its tooltip says so rather than that it stopped serving,
// while the badge stays Unreachable and the primary keeps its protection.
test('a silent writer is shown as unreachable without claiming it stopped serving', () => {
  const view = describeClusterMember(dataNode(1), {
    report: report([
      nodeHealth('postgres-orders-1', {
        reported_state: 'primary',
        health: 1,
        seconds_since_report: 45,
      }),
    ]),
  })
  expect(view.status.label).toBe('Unreachable')
  expect(view.role.title).toContain('last reported primary')
  expect(view.role.title).toContain('may still be serving')
  expect(view.role.title).not.toContain('not serving')
  expect(view.confirmedNotPrimary).toBe(false)
})
