// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { client } from '@/api/client/client.gen'

/**
 * Whether a plugin serves MCP itself, which is what connecting an agent to
 * its own endpoint needs. Nothing Temps keeps says so, so the plugin is
 * asked the way an app asks first, as `temps mcp add --plugin` does before
 * it creates a key (`apps/temps-cli/src/commands/mcp/plugin.ts`).
 *
 * The endpoint is the plugin's, not part of Temps's API, so no generated
 * function exists for it; the generated client still sends the request.
 */

/** Most bytes read of the answer. */
const MAX_PROBE_BYTES = 64 * 1024
const PROBE_TIMEOUT_MS = 5_000

/** Whether `text` answers the probe's `initialize`, and is no other message. */
function isInitialized(text: string): boolean {
  try {
    const answer = JSON.parse(text) as {
      jsonrpc?: unknown
      id?: unknown
      result?: { protocolVersion?: unknown }
    } | null
    return (
      answer?.jsonrpc === '2.0' &&
      answer.id === 1 &&
      typeof answer.result?.protocolVersion === 'string' &&
      /^\d{4}-\d{2}-\d{2}$/.test(answer.result.protocolVersion)
    )
  } catch {
    return false
  }
}

/** The data of each complete event in `text`. */
function eventData(text: string): string[] {
  const events = text.replace(/\r\n?/g, '\n').split('\n\n')
  return events.slice(0, -1).map((event) =>
    event
      .split('\n')
      .filter((line) => line.startsWith('data:'))
      .map((line) => line.slice('data:'.length).trim())
      .join('\n')
  )
}

/**
 * Reads the body up to the answer, which a stream may send after other
 * events and then keep open. Never more than `MAX_PROBE_BYTES`.
 */
export async function answersInitialize(response: Response): Promise<boolean> {
  const reader = response.body?.getReader()
  if (!reader) return false
  const stream =
    response.headers.get('content-type')?.includes('text/event-stream') ?? false
  const decoder = new TextDecoder()
  let text = ''
  try {
    while (text.length < MAX_PROBE_BYTES) {
      const { done, value } = await reader.read()
      if (done) break
      text += decoder.decode(value, { stream: true })
      if (stream && eventData(text).some(isInitialized)) return true
    }
  } finally {
    await reader.cancel().catch(() => undefined)
  }
  return stream
    ? eventData(`${text}\n\n`).some(isInitialized)
    : isInitialized(text)
}

/**
 * Asks the plugin. `false` is its answer: it is there and does not serve
 * MCP. A plugin that could not be asked throws, so that "not known" is
 * never shown as "no".
 */
export async function pluginServesMcp(
  name: string,
  signal?: AbortSignal,
  timeoutMs = PROBE_TIMEOUT_MS
): Promise<boolean> {
  const limit = new AbortController()
  const stop = () => limit.abort()
  const timer = setTimeout(stop, timeoutMs)
  // One that ended already tells nobody.
  if (signal?.aborted) stop()
  signal?.addEventListener('abort', stop)
  try {
    const { response } = await client.post({
      url: '/x/{name}/mcp',
      path: { name },
      headers: { Accept: 'application/json, text/event-stream' },
      body: {
        jsonrpc: '2.0',
        id: 1,
        method: 'initialize',
        params: {
          protocolVersion: '2025-03-26',
          capabilities: {},
          clientInfo: { name: 'temps-console', version: '1' },
        },
      },
      // Read here, a part at a time: a stream may never end.
      parseAs: 'stream',
      signal: limit.signal,
      throwOnError: false,
    })
    if (!response) throw new Error('The plugin did not answer')
    if (response.status >= 500) {
      await response.body?.cancel().catch(() => undefined)
      throw new Error(`The plugin answered ${response.status}`)
    }
    if (!response.ok) {
      await response.body?.cancel().catch(() => undefined)
      return false
    }
    return await answersInitialize(response)
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', stop)
  }
}
