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

/** One line per capability: where it is denied, or that it is not. */
export function capabilityStatusText(
  capability: HostCapabilityStatusResponse
): string {
  if (!capability.enforced) return 'Not enforced by this version'
  if (capability.nodes.length === 0) return 'Allowed everywhere'
  return `Denied on ${capability.nodes.join(', ')}`
}
