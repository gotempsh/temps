// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { ServiceClusterDnsStatus } from '@/api/client'
import { clusterDnsWarning } from './cluster-dns-warning'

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
    expect(warning?.remedy).toContain('deleting the service deletes it')
  })

  test('a control-plane service is warned about without a fix that would not work', () => {
    const warning = clusterDnsWarning(
      status({
        node_id: null,
        node_name: 'the control plane',
        cluster_dns_ready: false,
        state: 'not_provided_on_control_plane',
        reason:
          'Service orders-db on the control plane cannot resolve overlay addresses',
      })
    )
    expect(warning?.detail).toContain('on the control plane')
    expect(warning?.remedy).toBeNull()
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
