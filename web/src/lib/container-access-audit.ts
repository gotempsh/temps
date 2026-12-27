// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Presentation helpers for the `CONTAINER_COMMAND` and `CONTAINER_TERMINAL`
 * audit operations. A record says who used which container and how it ended,
 * never what the command was.
 */

import type { DeploymentTokenAuditActor } from '@/lib/visitor-enrich-audit'

const CONTAINER_ACCESS_OPERATIONS = new Set([
  'CONTAINER_COMMAND',
  'CONTAINER_TERMINAL',
])

type AuditData = Record<string, unknown> | undefined

export function isContainerAccess(operation: string): boolean {
  return CONTAINER_ACCESS_OPERATIONS.has(operation)
}

/** What a caller asked for in a container, and how it ended. */
export function describeContainerAccess(
  operation: string,
  data: AuditData
): string {
  const terminal = operation === 'CONTAINER_TERMINAL'
  const id = data?.container_id
  const container =
    typeof id === 'string' && id
      ? `container ${id.length > 12 ? id.slice(0, 12) : id}`
      : 'a container'
  const reason =
    typeof data?.reason === 'string' && data.reason ? ` (${data.reason})` : ''

  switch (data?.outcome) {
    case 'refused':
      return `Was refused ${terminal ? 'a terminal' : 'a command'} in ${container}${reason}`
    case 'failed':
      if (terminal) return `Could not open a terminal in ${container}${reason}`
      return data.reached_container === true
        ? `Command in ${container} failed and may still have run${reason}`
        : `Could not run a command in ${container}${reason}`
    default: {
      if (terminal) return `Opened a terminal in ${container}`
      const exitCode = data?.exit_code
      return typeof exitCode === 'number'
        ? `Ran a command in ${container} (exit code ${exitCode})`
        : `Ran a command in ${container}`
    }
  }
}

/** The deployment token behind a record that has no user account. */
export function containerAccessTokenActor(
  operation: string,
  data: AuditData
): DeploymentTokenAuditActor | null {
  if (!isContainerAccess(operation)) return null
  if (data?.auth_source !== 'deployment_token') return null
  const id = data.credential_id
  return { id: typeof id === 'number' ? id : null, name: null }
}
