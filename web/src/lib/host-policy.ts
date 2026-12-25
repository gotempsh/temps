// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  HostCapabilityStatusResponse,
  HostPolicyResponse,
} from '@/api/client/types.gen'

/** True when no machine refuses anything, so the card onboards instead. */
export function hostPolicyIsEmpty(policy: HostPolicyResponse): boolean {
  const machines = [policy.control_plane, ...policy.nodes]
  return machines.every(
    (machine) =>
      machine.reported &&
      machine.denied_capabilities.length === 0 &&
      machine.pinned_compose_checks.length === 0
  )
}

/** Whether every machine reported its policy, so "nowhere" can be claimed. */
export function everyMachineReported(policy: HostPolicyResponse): boolean {
  return [policy.control_plane, ...policy.nodes].every(
    (machine) => machine.reported
  )
}

/**
 * One line per capability: where it is denied, or that it is not. A machine
 * that did not report may deny it, so "allowed everywhere" needs them all.
 */
export function capabilityStatusText(
  capability: HostCapabilityStatusResponse,
  allReported: boolean
): string {
  if (!capability.enforced) return 'Not enforced by this version'
  if (capability.nodes.length > 0)
    return `Denied on ${capability.nodes.join(', ')}`
  return allReported ? 'Allowed everywhere' : 'No reported denials'
}
