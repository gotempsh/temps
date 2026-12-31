// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { client } from '@/api/client/client.gen'

/**
 * Whether a plugin serves MCP tools itself, which is what connecting an
 * agent to its own endpoint needs. Nothing Temps keeps says so, so the
 * plugin is asked the way an app asks first, as `temps mcp add --plugin`
 * does before it creates a key (`apps/temps-cli/src/commands/mcp/plugin.ts`).
 *
 * The endpoint is the plugin's, not part of Temps's API, so no generated
 * function exists for it. The request goes to the generated client's
 * address with the generated client's `fetch`, and not through its request
 * method: that one follows redirects and reads the whole body of every
 * refusal, and what a plugin answers is read here to a limit.
 */

/** Most bytes read of the answer. */
const MAX_PROBE_BYTES = 64 * 1024
const PROBE_TIMEOUT_MS = 5_000

/**
 * The answers that say there is no such endpoint. Any other refusal is a
 * reader who may not ask now (a session that ended, a limit) or a plugin
 * that cannot answer, and says nothing about what the plugin serves.
 */
const NO_ENDPOINT = new Set([404, 405, 501])

/** Whether `text` answers the probe's `initialize` with tools to offer. */
function isInitialized(text: string): boolean {
  try {
    const answer = JSON.parse(text) as {
      jsonrpc?: unknown
      id?: unknown
      result?: {
        protocolVersion?: unknown
        capabilities?: { tools?: unknown } | null
      }
    } | null
    const tools = answer?.result?.capabilities?.tools
    return (
      answer?.jsonrpc === '2.0' &&
      answer.id === 1 &&
      typeof answer.result?.protocolVersion === 'string' &&
      /^\d{4}-\d{2}-\d{2}$/.test(answer.result.protocolVersion) &&
      // A server of resources or prompts only has no tools to act with.
      typeof tools === 'object' &&
      tools !== null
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
 * events and then keep open. Never more than `MAX_PROBE_BYTES` of it,
 * however it is cut into parts.
 */
export async function answersInitialize(response: Response): Promise<boolean> {
  const reader = response.body?.getReader()
  if (!reader) return false
  const stream =
    response.headers.get('content-type')?.includes('text/event-stream') ?? false
  const decoder = new TextDecoder()
  let text = ''
  let read = 0
  try {
    while (read < MAX_PROBE_BYTES) {
      const { done, value } = await reader.read()
      if (done) break
      const part = value.subarray(0, MAX_PROBE_BYTES - read)
      read += part.byteLength
      text += decoder.decode(part, { stream: true })
      if (stream && eventData(text).some(isInitialized)) return true
    }
  } finally {
    await reader.cancel().catch(() => undefined)
  }
  return stream
    ? eventData(`${text}\n\n`).some(isInitialized)
    : isInitialized(text)
}

/** Why the plugin could not be asked, with the status pages explain it by. */
function notAsked(status: number): Error {
  return Object.assign(
    new Error(`The plugin's MCP endpoint answered ${status}`),
    {
      status,
      // What the console knows a session that ended by.
      ...(status === 401 ? { title: 'Authentication Required' } : {}),
    }
  )
}

/**
 * Asks the plugin. `false` is an answer: there is no such endpoint, it does
 * not answer MCP with tools, or it sits behind a redirect, which the CLI
 * refuses to follow with a key. A plugin that could not be asked throws, so
 * that "not known" is never shown as "no".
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
    const send = client.getConfig().fetch ?? globalThis.fetch
    const response = await send(
      client.buildUrl({ url: '/x/{name}/mcp', path: { name } }),
      {
        method: 'POST',
        // Seen, not followed.
        redirect: 'manual',
        signal: limit.signal,
        headers: {
          'Content-Type': 'application/json',
          Accept: 'application/json, text/event-stream',
        },
        body: JSON.stringify({
          jsonrpc: '2.0',
          id: 1,
          method: 'initialize',
          params: {
            protocolVersion: '2025-03-26',
            capabilities: {},
            clientInfo: { name: 'temps-console', version: '1' },
          },
        }),
      }
    )
    if (response.ok) return await answersInitialize(response)
    // Nothing of a refusal is read.
    await response.body?.cancel().catch(() => undefined)
    const redirected =
      response.type === 'opaqueredirect' ||
      (response.status >= 300 && response.status < 400)
    if (redirected || NO_ENDPOINT.has(response.status)) return false
    throw notAsked(response.status)
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener('abort', stop)
  }
}
