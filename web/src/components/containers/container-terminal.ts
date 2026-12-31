// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { client } from '@/api/client/client.gen'
import type { TerminalEvent } from '@/components/ai/chat-terminal'

interface TerminalTarget {
  projectId: string
  environmentId: string
  containerId: string
}

/** Where the shell is served: under the API base URL the console is using. */
export function containerTerminalUrl(
  { projectId, environmentId, containerId }: TerminalTarget,
  origin: string
): string {
  const path = client.buildUrl({
    url: '/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal',
    path: {
      project_id: projectId,
      environment_id: environmentId,
      container_id: containerId,
    },
  })
  const url = new URL(path, origin)
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
  return url.href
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
