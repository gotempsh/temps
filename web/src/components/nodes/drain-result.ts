// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

// What to tell the operator after a drain started: the server's warnings
// (a replacement sharing a node with another replica, a redeploy whose image
// platforms could not be verified) and any shortfall.

export interface DrainResultToast {
  tone: 'success' | 'warning'
  title: string
  description?: string
}

function stringList(value: unknown): string[] {
  return Array.isArray(value)
    ? value.filter((item): item is string => typeof item === 'string')
    : []
}

export function drainResultToast(data: unknown): DrainResultToast {
  const body =
    data && typeof data === 'object' ? (data as Record<string, unknown>) : {}
  const notes = stringList(body.warnings)
  const shortfall =
    typeof body.replica_shortfall === 'number' ? body.replica_shortfall : 0
  if (shortfall > 0) {
    notes.push(
      `${shortfall} replica(s) had no other node to run on and stay short until this node is undrained.`
    )
  }
  if (notes.length === 0)
    return { tone: 'success', title: 'Node is now draining' }
  return {
    tone: 'warning',
    title: 'Node is now draining',
    description: notes.join(' '),
  }
}
