// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Connecting an app to the MCP endpoint a plugin serves itself
 * (`mcp add --plugin <name>`), instead of to Temps's own.
 */

import { randomBytes } from 'node:crypto'
import type { McpProbeResult } from './probe.js'

/** Apps that can keep a second server's key out of the user's shell profile. */
export const PLUGIN_CLIENT_IDS = ['claude-code', 'claude-desktop', 'cursor', 'vscode', 'windsurf', 'zed'] as const

/** Days until a key made for a plugin connection expires. */
export const PLUGIN_KEY_DAYS = 90

/** Names that are Temps's own: its entry in an app, and its plugin API. */
const RESERVED = new Set(['temps', 'plugins'])

/** Why `name` cannot be connected, or undefined: the server's own rule for plugin names. */
export function pluginNameProblem(name: string): string | undefined {
  if (!/^[a-z0-9](?:[a-z0-9-]{0,62}[a-z0-9])?$/.test(name)) {
    return `"${name}" is not a plugin name: lowercase letters, digits and inner hyphens, at most 64 characters.`
  }
  if (RESERVED.has(name)) return `A plugin named "${name}" cannot be connected: Temps uses that name itself.`
  return undefined
}

/** Where a plugin serves MCP, under the instance's web root. */
export function pluginMcpUrl(webUrl: string, plugin: string): string {
  return `${webUrl.replace(/\/+$/, '')}/api/x/${plugin}/mcp`
}

/** Whether an app's entry is this plugin's endpoint, on any instance. */
export function isPluginMcpUrl(url: string | null, plugin: string): boolean {
  if (!url) return false
  try {
    // An instance may be served under a path of its own.
    return new URL(url).pathname.endsWith(`/api/x/${plugin}/mcp`)
  } catch {
    return false
  }
}

/**
 * What a plugin reads of its caller, and no role. Not the `mcp-` name of a
 * key `mcp add` makes for Temps itself: that one tells the console an agent
 * can operate the instance, which this key cannot.
 */
export function pluginKeyBody(plugin: string, clientId: string, write: boolean, now: Date = new Date()) {
  const expires = new Date(now.getTime() + PLUGIN_KEY_DAYS * 24 * 60 * 60 * 1000)
  return {
    name: `plugin-mcp-${plugin}-${clientId}-${now.toISOString().slice(0, 10)}-${randomBytes(3).toString('hex')}`,
    role_type: 'custom',
    permissions: write ? ['projects:read', 'projects:write'] : ['projects:read'],
    expires_at: expires.toISOString(),
  }
}

/** Most bytes read of a probe's answer. */
const MAX_PROBE_BYTES = 64 * 1024

/**
 * Whether the plugin answers MCP, asked with the login before a key exists.
 * The login goes to its own instance, which takes it off the request before
 * the plugin sees it.
 */
export async function probePluginMcp(url: string, apiKey: string, timeoutMs = 10_000): Promise<McpProbeResult> {
  try {
    const response = await fetch(url, {
      method: 'POST',
      redirect: 'error',
      signal: AbortSignal.timeout(timeoutMs),
      headers: {
        Authorization: `Bearer ${apiKey}`,
        'Content-Type': 'application/json',
        Accept: 'application/json, text/event-stream',
      },
      body: JSON.stringify({
        jsonrpc: '2.0',
        id: 1,
        method: 'initialize',
        params: { protocolVersion: '2025-03-26', capabilities: {}, clientInfo: { name: 'temps-cli', version: '1' } },
      }),
    })
    if (!response.ok) {
      await response.body?.cancel().catch(() => undefined)
      return { supported: false, reason: `the plugin's MCP endpoint answered ${response.status}` }
    }
    return (await readInitialized(response))
      ? { supported: true }
      : { supported: false, reason: 'it does not serve MCP itself' }
  } catch (error) {
    return { supported: false, reason: error instanceof Error ? error.message : String(error) }
  }
}

/** Whether `text` is the answer to the probe's `initialize`, and not a notification or another message. */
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
      .join('\n'),
  )
}

/** Reads the body up to the answer, which a stream may send after other events and then stay open. */
async function readInitialized(response: Response): Promise<boolean> {
  const reader = response.body?.getReader()
  if (!reader) return false
  const stream = response.headers.get('content-type')?.includes('text/event-stream') ?? false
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
  return stream ? eventData(`${text}\n\n`).some(isInitialized) : isInitialized(text)
}
