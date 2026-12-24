// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { OutboundConnection } from '@/api/client/types.gen'

export type OutboundTriggerGroup = {
  trigger: OutboundConnection['trigger']
  label: string
  destinations: OutboundConnection[]
}

const GROUPS: { trigger: OutboundConnection['trigger']; label: string }[] = [
  { trigger: 'automatic', label: 'On its own' },
  { trigger: 'configured', label: 'For something you connected' },
  { trigger: 'on_request', label: 'Only when asked' },
]

/** The destinations under what makes Temps contact them, empty groups left out. */
export function groupDestinations(
  destinations: OutboundConnection[]
): OutboundTriggerGroup[] {
  return GROUPS.map((group) => ({
    ...group,
    destinations: destinations.filter(
      (destination) => destination.trigger === group.trigger
    ),
  })).filter((group) => group.destinations.length > 0)
}

/**
 * Every address the server may contact now, one per line with its ports, for
 * pasting into a firewall. A host several features use appears once.
 */
export function firewallAllowlist(destinations: OutboundConnection[]): string {
  const ports = new Map<string, Set<string>>()
  for (const destination of destinations) {
    if (destination.stopped) continue
    for (const host of destination.hosts) {
      const known = ports.get(host) ?? new Set<string>()
      destination.ports.forEach((port) => known.add(port))
      ports.set(host, known)
    }
  }
  return [...ports]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([host, known]) => `${host} ${[...known].sort().join(',')}`)
    .join('\n')
}
