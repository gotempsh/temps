// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ServiceClusterDnsStatus } from '@/api/client'
import {
  clusterDnsNeedsRecheck,
  clusterDnsWarning,
} from './cluster-dns-warning'

function status(
  overrides: Partial<ServiceClusterDnsStatus>
): ServiceClusterDnsStatus {
  return {
    service_id: 12,
    service_name: 'orders-db',
    node_id: 3,
    node_name: 'worker-b',
    container_name: 'postgres-orders-db',
    cluster_dns_enabled: true,
    cluster_dns_ready: true,
    state: 'ready',
    reason: null,
    action: null,
    checked_at: '2026-12-05T10:00:00Z',
    ...overrides,
  }
}

describe('clusterDnsWarning', () => {
  test('a container created before cluster DNS is warned about with the server reason and the fix', () => {
    const reason =
      'Service orders-db on node worker-b was created before cluster DNS was enabled there'
    const warning = clusterDnsWarning(
      status({
        cluster_dns_ready: false,
        state: 'created_before_cluster_dns',
        reason,
        action: 'recreate_container',
      })
    )
    expect(warning?.detail).toBe(reason)
    expect(warning?.remedy).toContain('Recreate the container')
    expect(warning?.remedy).toContain('restarting keeps the old resolver')
    expect(warning?.remedy).toContain('existing data volume')
    expect(warning?.remedy).toContain('with the same PGDATA')
    // The same action covers an imported container, which deleting the
    // service only forgets: what deleting does is the server's reason to say.
    expect(warning?.remedy).not.toContain('deleting the service')
  })

  test('a control-plane container is fixed by stopping and starting the service', () => {
    const warning = clusterDnsWarning(
      status({
        node_id: null,
        node_name: 'the control plane',
        cluster_dns_ready: false,
        state: 'created_before_cluster_dns',
        reason:
          'Service orders-db on the control plane was created before it was given the cluster resolver',
        action: 'stop_and_start_service',
      })
    )
    expect(warning?.detail).toContain('on the control plane')
    expect(warning?.remedy).toBe(
      'Stop and Start the service to recreate the container (data is kept).'
    )
  })

  test('a stale container with no action still warns, without a fix', () => {
    const warning = clusterDnsWarning(
      status({
        cluster_dns_ready: false,
        state: 'created_before_cluster_dns',
        reason: 'why',
        action: null,
      })
    )
    expect(warning?.detail).toBe('why')
    expect(warning?.remedy).toBeNull()
  })

  // Only the server knows whether it checked where the data is (an older one
  // does not), so the console's own text never promises that it is kept. The
  // server names no action when a new container would not see the data.
  test('never promises that the data is kept, nor sends to a new container one whose data is elsewhere', () => {
    const promise = /data is kept|keeps? (the|its) data/
    const stale = {
      cluster_dns_ready: false,
      state: 'created_before_cluster_dns' as const,
    }
    const safe = clusterDnsWarning(
      status({ ...stale, reason: 'why', action: 'recreate_container' })
    )
    expect(safe?.remedy).not.toMatch(promise)
    expect(safe?.remedy).toContain('Dump the database first')

    const reason =
      "Do not remove or recreate this container: its data is not on the service's volume but in the container's own filesystem"
    for (const action of [null, undefined]) {
      const warning = clusterDnsWarning(status({ ...stale, reason, action }))
      expect(warning?.detail).toBe(reason)
      expect(warning?.remedy).toBeNull()
      expect(JSON.stringify(warning)).not.toMatch(promise)
    }
  })

  test('nothing is shown when ready, off, not needed, unknown or not loaded', () => {
    expect(clusterDnsWarning(undefined)).toBeNull()
    expect(clusterDnsWarning(status({}))).toBeNull()
    for (const state of ['disabled', 'not_needed', 'unknown'] as const) {
      expect(
        clusterDnsWarning(
          status({ cluster_dns_ready: false, state, reason: 'why' })
        )
      ).toBeNull()
    }
  })
})

describe('clusterDnsNeedsRecheck', () => {
  test('a service that is running again is read again', () => {
    expect(clusterDnsNeedsRecheck('stopped', 'running')).toBe(true)
    expect(clusterDnsNeedsRecheck('starting', 'running')).toBe(true)
  })

  test('nothing else reads it again', () => {
    expect(clusterDnsNeedsRecheck(undefined, 'running')).toBe(false)
    expect(clusterDnsNeedsRecheck('running', 'running')).toBe(false)
    expect(clusterDnsNeedsRecheck('running', 'stopped')).toBe(false)
    expect(clusterDnsNeedsRecheck('stopped', 'starting')).toBe(false)
  })
})
