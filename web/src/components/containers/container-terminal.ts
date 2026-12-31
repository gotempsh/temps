// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ContainerTerminalCapabilityResponse } from '@/api/client'
import { client } from '@/api/client/client.gen'
import type { TerminalEvent } from '@/components/ai/chat-terminal'
import { problemDetail } from '@/lib/api-problem'
import { httpStatusOf } from '@/lib/http-error-status'
import { formatBytes } from '@/lib/utils'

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

/**
 * What a failed check says when it is an answer: access is gone (401, 403) or
 * the container is (404). `null` for a failure to get one.
 */
export function refusalAnswer(
  error: unknown
): ContainerTerminalCapabilityResponse | null {
  if (![401, 403, 404].includes(httpStatusOf(error) ?? 0)) return null
  return {
    available: false,
    reason: problemDetail(error, 'The server gave no reason.'),
  }
}

/**
 * Remembers which modes a program switched on or off (the alternate screen,
 * mouse reports, a hidden cursor) in output that is not shown.
 */
function skippedModes() {
  const modes = new Map<string, 'h' | 'l'>()
  const decoder = new TextDecoder('latin1')
  // A sequence can be split between two messages.
  let unfinished = ''
  return {
    read(data: Uint8Array) {
      const text = unfinished + decoder.decode(data)
      // eslint-disable-next-line no-control-regex -- escape sequences
      for (const [, list, set] of text.matchAll(/\x1b\[\?([\d;]+)([hl])/g)) {
        for (const mode of list.split(';')) {
          modes.delete(mode)
          modes.set(mode, set as 'h' | 'l')
        }
      }
      // eslint-disable-next-line no-control-regex -- escape sequences
      unfinished = /\x1b(\[(\?[\d;]{0,32})?)?$/.exec(text)?.[0] ?? ''
    },
    /** The sequences that leave the terminal as the skipped output would. */
    take(): string {
      const sequences = [...modes].map(([mode, set]) => `\x1b[?${mode}${set}`)
      modes.clear()
      unfinished = ''
      return sequences.join('')
    },
  }
}

/** What of xterm.js the writer needs. */
interface OutputTerminal {
  write(data: Uint8Array | string, onParsed?: () => void): void
}

/** Output waiting to be drawn. xterm.js throws above 50 MB. */
const MAX_PENDING_OUTPUT_BYTES = 8 * 1024 * 1024

/**
 * Writes a shell's output to `terminal`. A command that prints faster than the
 * browser draws ("cat" on a huge file) would fill the terminal's queue until
 * it throws, so above the limit output is skipped, which is said in its place
 * once the terminal has caught up.
 */
export function terminalOutputWriter(
  terminal: OutputTerminal,
  maxPending = MAX_PENDING_OUTPUT_BYTES
): (data: Uint8Array) => void {
  let pending = 0
  let skipped = 0
  const modes = skippedModes()
  return (data) => {
    // Until it has caught up, so that skipping does not turn on and off.
    if (skipped > 0 || (pending > 0 && pending + data.length > maxPending)) {
      skipped += data.length
      modes.read(data)
      return
    }
    pending += data.length
    terminal.write(data, () => {
      pending -= data.length
      if (pending > 0 || skipped === 0) return
      // The skipped part may have been what turned a color off again, or a
      // program leaving the full screen it had taken.
      terminal.write(
        `${modes.take()}\x1b[0m\r\n[${formatBytes(skipped)} of output skipped: it came faster than it can be shown]\r\n`
      )
      skipped = 0
    })
  }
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
