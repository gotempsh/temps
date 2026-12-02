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
    return new URL(url).pathname === `/api/x/${plugin}/mcp`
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
    const text = await readBounded(response, MAX_PROBE_BYTES)
    if (!response.ok) {
      return { supported: false, reason: `the plugin's MCP endpoint answered ${response.status}` }
    }
    // Plain JSON, or the first event of a stream.
    const json = text.match(/^data:\s*(\{.*\})\s*$/m)?.[1] ?? text
    const answer = JSON.parse(json) as { result?: { protocolVersion?: unknown } } | null
    if (typeof answer?.result?.protocolVersion !== 'string') throw new SyntaxError()
    return { supported: true }
  } catch (error) {
    if (error instanceof SyntaxError) {
      return { supported: false, reason: 'it does not serve MCP itself' }
    }
    return { supported: false, reason: error instanceof Error ? error.message : String(error) }
  }
}

/** The start of a body; a stream that stays open is left after its first event. */
async function readBounded(response: Response, limit: number): Promise<string> {
  const reader = response.body?.getReader()
  if (!reader) return ''
  const stream = response.headers.get('content-type')?.includes('text/event-stream') ?? false
  const decoder = new TextDecoder()
  let text = ''
  try {
    while (text.length < limit) {
      const { done, value } = await reader.read()
      if (done) break
      text += decoder.decode(value, { stream: true })
      if (stream && /^data:.*\r?\n\r?\n/m.test(text)) break
    }
  } finally {
    await reader.cancel().catch(() => undefined)
  }
  return text
}
