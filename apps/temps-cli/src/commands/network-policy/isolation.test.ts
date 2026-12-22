// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import type { ProjectIsolationFlow, ProjectIsolationResponse } from '../../api/types.gen.js'
import { buildCreateRuleBody, registerNetworkPolicyCommands } from './index.js'
import { allowCommand, changeConsequence, describeFlow, parseIsolationMode } from './isolation.js'

function flow(overrides: Partial<ProjectIsolationFlow> = {}): ProjectIsolationFlow {
  return {
    from: { kind: 'deployment', id: 4, name: 'shop / production' },
    to: { kind: 'service', id: 9, name: 'ledger-db' },
    protocol: 'tcp',
    port: 5432,
    ...overrides,
  }
}

function isolation(overrides: Partial<ProjectIsolationResponse> = {}): ProjectIsolationResponse {
  return { mode: 'off', configured: false, reason: null, setup_path: null, nodes: [], flows: [], ...overrides }
}

describe('parseIsolationMode', () => {
  test.each(['off', 'observe', 'enforce'] as const)('accepts %p', (mode) => {
    expect(parseIsolationMode(mode)).toBe(mode)
  })

  test.each(['on', 'shadow', 'Enforce', ''])('rejects %p and names what is accepted', (mode) => {
    expect(() => parseIsolationMode(mode)).toThrow('expected one of off, observe, enforce')
  })
})

describe('changeConsequence', () => {
  test('enforcing without having observed says the effect is unknown', () => {
    expect(changeConsequence(isolation(), 'enforce')).toContain('Nothing has been observed yet')
  })

  test('enforcing after observing counts what would be cut', () => {
    expect(changeConsequence(isolation({ mode: 'observe', flows: [flow()] }), 'enforce')).toContain(
      '1 connection between projects seen in the last hour will be blocked',
    )
    expect(changeConsequence(isolation({ mode: 'observe' }), 'enforce')).toContain(
      'No traffic between projects was seen',
    )
  })

  test('leaving enforcement says projects are open to each other again', () => {
    for (const mode of ['off', 'observe'] as const) {
      expect(changeConsequence(isolation({ mode: 'enforce' }), mode)).toContain('reach each other again')
    }
  })

  test('a change that blocks and opens nothing asks nothing', () => {
    expect(changeConsequence(isolation(), 'observe')).toBeNull()
    expect(changeConsequence(isolation({ mode: 'observe' }), 'off')).toBeNull()
    expect(changeConsequence(isolation({ mode: 'enforce' }), 'enforce')).toBeNull()
  })
})

describe('flows', () => {
  test('names both ends and the port', () => {
    expect(describeFlow(flow())).toBe('shop / production → ledger-db (tcp/5432)')
  })

  test('the suggested command is one rules create accepts', () => {
    const peers = [
      { to: flow().to, kind: 'service', ref: '9' },
      { to: { kind: 'deployment', id: 7, name: 'ledger / production' }, kind: 'workload', ref: 'deployment/7' },
    ]
    for (const peer of peers) {
      const command = allowCommand(flow({ to: peer.to }))
      const flag = (name: string) => command.match(new RegExp(`--${name} (\\S+)`))?.[1] ?? ''
      expect(
        buildCreateRuleBody({
          subjectKind: flag('subject-kind'),
          subjectId: flag('subject-id'),
          direction: flag('direction'),
          peerKind: flag('peer-kind'),
          peer: flag('peer'),
          action: flag('action'),
          protocol: flag('protocol'),
          port: flag('port'),
        }),
      ).toMatchObject({
        subject_kind: 'deployment',
        subject_id: 4,
        direction: 'egress',
        action: 'allow',
        peer_kind: peer.kind,
        peer_ref: peer.ref,
        protocol: 'tcp',
        port_start: 5432,
      })
    }
  })
})

test('isolation show and set are registered under network-policy', () => {
  const program = new Command()
  registerNetworkPolicyCommands(program)
  const group = program.commands
    .find((command) => command.name() === 'network-policy')
    ?.commands.find((command) => command.name() === 'isolation')
  expect(group?.commands.map((command) => command.name())).toEqual(['show', 'set'])
})
