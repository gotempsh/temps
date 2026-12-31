// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { TerminalEvent } from '@/components/ai/chat-terminal'

interface TerminalTarget {
  projectId: string
  environmentId: string
  containerId: string
}

export function containerTerminalUrl(
  { projectId, environmentId, containerId }: TerminalTarget,
  location: Pick<Location, 'protocol' | 'host'>
): string {
  const protocol = location.protocol === 'https:' ? 'wss:' : 'ws:'
  return `${protocol}//${location.host}/api/projects/${projectId}/environments/${environmentId}/containers/${encodeURIComponent(containerId)}/terminal`
}

/** Why a session is over, given how its connection ended. */
export function describeSessionEnd(
  opened: boolean,
  event: TerminalEvent | null
): string {
  if (event?.type === 'error') return event.message
  if (event?.type === 'exit') return `Shell exited with code ${event.code}`
  if (!opened) return 'Could not connect to the terminal'
  return 'Connection closed. Terminals close after 15 minutes without input.'
}
