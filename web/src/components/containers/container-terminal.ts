// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { client } from '@/api/client/client.gen'
import type { TerminalEvent } from '@/components/ai/chat-terminal'

interface TerminalTarget {
  projectId: string
  environmentId: string
  containerId: string
}

/**
 * Where the shell is served: under the API base URL the console is using,
 * resolved against the page (`document.baseURI`) as its other requests are.
 */
export function containerTerminalUrl(
  { projectId, environmentId, containerId }: TerminalTarget,
  pageUrl: string
): string {
  const path = client.buildUrl({
    url: '/projects/{project_id}/environments/{environment_id}/containers/{container_id}/terminal',
    path: {
      project_id: projectId,
      environment_id: environmentId,
      container_id: containerId,
    },
  })
  const url = new URL(path, pageUrl)
  url.protocol = url.protocol === 'https:' ? 'wss:' : 'ws:'
  return url.href
}

/**
 * The API's host when it is not the page's. The server refuses a terminal
 * opened from a page on another host, since browsers apply no CORS to
 * WebSockets, and the browser does not say why it was refused.
 */
export function foreignApiHost(
  terminalUrl: string,
  pageHost: string
): string | null {
  const { host } = new URL(terminalUrl)
  return host === pageHost ? null : host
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
