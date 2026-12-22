// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import {
  nodeRoleChangeCommand,
  nodeSchedulingRole,
  topologyRoleSignature,
  targetNodesHint,
} from './node-role'

describe('nodeSchedulingRole', () => {
  test('reads the temps.sh/role label', () => {
    expect(nodeSchedulingRole({ 'temps.sh/role': 'dedicated' })).toBe(
      'dedicated'
    )
    expect(
      nodeSchedulingRole({ 'temps.sh/role': 'builder', gpu: 'true' })
    ).toBe('builder')
    expect(
      nodeSchedulingRole({ 'temps.sh/role': 'edge', region: 'us-east' })
    ).toBe('edge')
  })

  test('is null for an ordinary worker or an unknown role', () => {
    expect(nodeSchedulingRole({})).toBeNull()
    expect(nodeSchedulingRole({ region: 'us' })).toBeNull()
    expect(nodeSchedulingRole({ 'temps.sh/role': 'worker' })).toBeNull()
    expect(nodeSchedulingRole({ 'temps.sh/role': 'Dedicated' })).toBeNull()
  })

  test('ignores look-alike keys and malformed labels', () => {
    expect(nodeSchedulingRole({ 'temps.dedicated': 'true' })).toBeNull()
    expect(nodeSchedulingRole({ role: 'dedicated' })).toBeNull()
    expect(nodeSchedulingRole(null)).toBeNull()
    expect(nodeSchedulingRole(undefined)).toBeNull()
    expect(nodeSchedulingRole('temps.sh/role=dedicated')).toBeNull()
    expect(nodeSchedulingRole(['dedicated'])).toBeNull()
  })
})

describe('targetNodesHint', () => {
  test('keeps the plain hint when no node is dedicated', () => {
    expect(targetNodesHint([{ labels: {} }])).toBe(
      'Restrict deployments to specific nodes. Leave empty to use all active nodes.'
    )
  })

  test('explains that an empty selection skips dedicated nodes', () => {
    const hint = targetNodesHint([
      { labels: {} },
      { labels: { 'temps.sh/role': 'dedicated' } },
    ])
    expect(hint).toContain('except dedicated ones')
    expect(hint).toContain('label selectors never match it')
  })

  test('an edge node alone does not change the hint', () => {
    expect(
      targetNodesHint([{ labels: { 'temps.sh/role': 'edge' } }])
    ).not.toContain('dedicated')
  })

  test('a builder node alone does not change the hint', () => {
    expect(
      targetNodesHint([{ labels: { 'temps.sh/role': 'builder' } }])
    ).not.toContain('dedicated')
  })
})

describe('nodeRoleChangeCommand', () => {
  test('offers to make an ordinary worker dedicated', () => {
    expect(nodeRoleChangeCommand({})).toBe(
      'temps agent labels set temps.sh/role=dedicated'
    )
    expect(nodeRoleChangeCommand(null)).toBe(
      'temps agent labels set temps.sh/role=dedicated'
    )
  })

  test('offers to clear the role of a dedicated or builder node', () => {
    for (const role of ['dedicated', 'builder']) {
      expect(nodeRoleChangeCommand({ 'temps.sh/role': role })).toBe(
        'temps agent labels unset temps.sh/role'
      )
    }
  })
})

describe('topologyRoleSignature', () => {
  const node = (id: number, labels: unknown, status = 'active') => ({
    id,
    role: 'worker',
    status,
    labels,
    public_ingress_enabled: false,
  })

  test('ignores the order of the nodes and labels the status does not read', () => {
    expect(topologyRoleSignature([node(1, {}), node(2, { zone: 'a' })])).toBe(
      topologyRoleSignature([node(2, { zone: 'b' }), node(1, {})])
    )
  })

  test('changes when a node is relabelled, changes state, opens ingress or is blocked', () => {
    const before = topologyRoleSignature([node(1, { 'temps.sh/role': 'edge' })])
    expect(topologyRoleSignature([node(1, {})])).not.toBe(before)
    expect(
      topologyRoleSignature([node(1, { 'temps.sh/role': 'edge' }, 'offline')])
    ).not.toBe(before)
    expect(
      topologyRoleSignature([
        {
          ...node(1, { 'temps.sh/role': 'edge' }),
          public_ingress_enabled: true,
        },
      ])
    ).not.toBe(before)
    expect(
      topologyRoleSignature([
        {
          ...node(1, { 'temps.sh/role': 'edge' }),
          placement_block: { code: 'NodeDiskFull' },
        },
      ])
    ).not.toBe(before)
  })

  test('changes when a worker first reports its architecture', () => {
    // Until then the status says its builds have to wait.
    const joined = { ...node(1, {}), architecture: null }
    expect(
      topologyRoleSignature([{ ...joined, architecture: 'linux/arm64' }])
    ).not.toBe(topologyRoleSignature([joined]))
  })
})
