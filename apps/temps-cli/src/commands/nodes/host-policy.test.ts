// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { registerNodesCommands } from './index.js'
import { describeHostCapability, describeMachinePolicy } from './host-policy.js'

const capability = {
  name: 'container_exec',
  label: 'Container exec and terminal',
  refuses: 'opening an exec session or terminal in a workload',
  enforced: true,
  denied: false,
  reason: null,
  nodes: [] as string[],
}

const machine = {
  node_id: 4,
  node: 'worker-a',
  reported: true,
  denied_capabilities: [] as string[],
  pinned_compose_checks: [] as string[],
}

describe('registration', () => {
  test('nodes host-policy is registered with --json', () => {
    const program = new Command()
    registerNodesCommands(program)
    const nodes = program.commands.find((c) => c.name() === 'nodes')!
    const command = nodes.commands.find((c) => c.name() === 'host-policy')
    expect(command).toBeDefined()
    expect(command!.options.map((o) => o.long)).toContain('--json')
  })
})

describe('describeHostCapability', () => {
  test('names the machines that deny it', () => {
    expect(describeHostCapability(capability, true)).toBe('allowed everywhere')
    // A machine that did not report may deny it: no universal claim.
    expect(describeHostCapability(capability, false)).toBe('no reported denials')
    expect(
      describeHostCapability({ ...capability, nodes: ['control-plane', 'worker-a'] }, false)
    ).toBe('denied on control-plane, worker-a')
    expect(describeHostCapability({ ...capability, enforced: false }, true)).toBe(
      'not enforced by this version'
    )
  })
})

describe('describeMachinePolicy', () => {
  test('lists denials and pins, and calls an unreported agent unknown', () => {
    expect(describeMachinePolicy(machine)).toBe('no restrictions')
    expect(
      describeMachinePolicy({
        ...machine,
        denied_capabilities: ['container_exec'],
        pinned_compose_checks: ['privileged'],
      })
    ).toBe('denies container_exec; pins Compose checks privileged')
    expect(describeMachinePolicy({ ...machine, reported: false })).toContain('not reported')
  })
})
