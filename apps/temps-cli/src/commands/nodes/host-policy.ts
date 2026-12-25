// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { Command } from 'commander'
import { requireAuth } from '../../config/store.js'
import { setupClient, getErrorMessage } from '../../lib/api-client.js'
import { getHostPolicy } from '../../api/sdk.gen.js'
import type {
  HostCapabilityStatusResponse,
  HostPolicyMachineResponse,
  HostPolicyResponse,
} from '../../api/types.gen.js'
import { withSpinner } from '../../ui/spinner.js'
import { newline, header, icons, json, colors } from '../../ui/output.js'

// ============================================================================
// Presentation (unit tested)
// ============================================================================

/**
 * Where a capability is denied, or that it is not, in one line. A machine
 * that did not report may deny it, so "allowed everywhere" needs them all.
 */
export function describeHostCapability(
  capability: HostCapabilityStatusResponse,
  allReported: boolean
): string {
  if (!capability.enforced) return 'not enforced by this version'
  if (capability.nodes.length > 0) return `denied on ${capability.nodes.join(', ')}`
  return allReported ? 'allowed everywhere' : 'no reported denials'
}

/** What one machine refuses, in one line. Unreported is unknown, not none. */
export function describeMachinePolicy(machine: HostPolicyMachineResponse): string {
  if (!machine.reported) return 'not reported (its agent predates the host policy file)'
  const parts: string[] = []
  if (machine.denied_capabilities.length > 0) {
    parts.push(`denies ${machine.denied_capabilities.join(', ')}`)
  }
  if (machine.pinned_compose_checks.length > 0) {
    parts.push(`pins Compose checks ${machine.pinned_compose_checks.join(', ')}`)
  }
  return parts.length > 0 ? parts.join('; ') : 'no restrictions'
}

// ============================================================================
// Command
// ============================================================================

async function hostPolicyAction(options: { json?: boolean }): Promise<void> {
  await requireAuth()
  await setupClient()

  const result: HostPolicyResponse = await withSpinner('Reading host policies...', async () => {
    const { data, error } = await getHostPolicy()
    if (error || !data) {
      throw new Error(getErrorMessage(error))
    }
    return data
  })

  if (options.json) {
    json(result)
    return
  }

  newline()
  header(`${icons.info} Host policy`)
  const allReported = [result.control_plane, ...result.nodes].every((machine) => machine.reported)
  for (const capability of result.capabilities) {
    const line = describeHostCapability(capability, allReported)
    const colored = capability.nodes.length > 0 ? colors.warning(line) : colors.muted(line)
    console.log(`  ${capability.name.padEnd(22)} ${colored}`)
  }
  newline()
  for (const machine of [result.control_plane, ...result.nodes]) {
    console.log(`  ${colors.bold(machine.node)}: ${describeMachinePolicy(machine)}`)
  }
  newline()
  console.log(`  ${colors.muted(result.change_instructions)}`)
  newline()
}

export function registerNodesHostPolicyCommand(nodes: Command): void {
  nodes
    .command('host-policy')
    .description(
      "Show what each machine's host policy file refuses whatever the API is asked. " +
        'Read-only: edit the file on the machine and restart Temps there to change it'
    )
    .option('--json', 'Output in JSON format')
    .action(hostPolicyAction)
}
