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
