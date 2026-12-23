// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  hardeningChange,
  nodesWithoutMtls,
  settingClosesCheck,
  sharedJoinTokenAccepted,
  type NodeTransportCheck,
  type NodeTransportStatus,
} from './node-transport'

function check(overrides: Partial<NodeTransportCheck>): NodeTransportCheck {
  return {
    configured: false,
    reason: 'open',
    setup_path: '/settings/nodes',
    setting: 'multi_node.require_mtls',
    value: false,
    hardened_value: true,
    ...overrides,
  }
}

describe('hardeningChange', () => {
  test('sends only the one setting, at its hardened value', () => {
    expect(hardeningChange('mtls', { hardened_value: true })).toEqual({
      multi_node: { require_mtls: true },
    })
    expect(
      hardeningChange('shared_join_token', { hardened_value: false })
    ).toEqual({ multi_node: { legacy_shared_token_enabled: false } })
  })
})

function status(overrides: Partial<NodeTransportStatus>): NodeTransportStatus {
  return {
    mtls: check({}),
    shared_join_token: check({
      setting: 'multi_node.legacy_shared_token_enabled',
      value: true,
      hardened_value: false,
    }),
    has_shared_join_token: true,
    nodes: [
      {
        node_id: 1,
        name: 'worker-a',
        role: 'worker',
        status: 'active',
        mtls: true,
      },
    ],
    ...overrides,
  }
}

describe('settingClosesCheck', () => {
  test('an open check whose setting is not hardened is closed by the setting', () => {
    expect(settingClosesCheck('mtls', status({}))).toBe(true)
    expect(settingClosesCheck('shared_join_token', status({}))).toBe(true)
  })
  test('mutual TLS is not offered while a node is still reached without it', () => {
    const plain = status({
      nodes: [
        {
          node_id: 1,
          name: 'worker-a',
          role: 'worker',
          status: 'active',
          mtls: true,
        },
        {
          node_id: 2,
          name: 'worker-b',
          role: 'worker',
          status: 'active',
          mtls: false,
        },
      ],
    })
    expect(settingClosesCheck('mtls', plain)).toBe(false)
    // The join token does not depend on how nodes are reached.
    expect(settingClosesCheck('shared_join_token', plain)).toBe(true)
  })
  test('a required-but-not-in-place check needs more than the setting', () => {
    expect(
      settingClosesCheck('mtls', status({ mtls: check({ value: true }) }))
    ).toBe(false)
  })
  test('a configured check has nothing to change', () => {
    expect(
      settingClosesCheck(
        'mtls',
        status({ mtls: check({ configured: true, value: true, reason: null }) })
      )
    ).toBe(false)
  })
})

describe('nodesWithoutMtls', () => {
  test('names only the nodes reached without mutual TLS', () => {
    expect(
      nodesWithoutMtls({
        mtls: check({}),
        shared_join_token: check({
          setting: 'multi_node.legacy_shared_token_enabled',
        }),
        has_shared_join_token: false,
        nodes: [
          {
            node_id: 1,
            name: 'worker-a',
            role: 'worker',
            status: 'active',
            mtls: true,
          },
          {
            node_id: 2,
            name: 'worker-b',
            role: 'worker',
            status: 'active',
            mtls: false,
          },
        ],
      })
    ).toEqual(['worker-b'])
  })
})

describe('sharedJoinTokenAccepted', () => {
  const transport = (value: boolean): NodeTransportStatus => ({
    mtls: check({}),
    shared_join_token: check({
      setting: 'multi_node.legacy_shared_token_enabled',
      value,
      hardened_value: false,
    }),
    has_shared_join_token: true,
    nodes: [],
  })
  test('follows the setting once the status is known', () => {
    expect(sharedJoinTokenAccepted(transport(true))).toBe(true)
    expect(sharedJoinTokenAccepted(transport(false))).toBe(false)
  })
  test('keeps the join steps while the status is unknown', () => {
    expect(sharedJoinTokenAccepted(undefined)).toBe(true)
  })
})
