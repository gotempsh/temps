// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

export interface McpProbeResult {
  supported: boolean
  groups?: Array<{ key: string; label: string }>
  reason?: string
}

/**
 * Unauthenticated capability check against `GET /mcp/tools` (see ADR-039).
 * Deliberately does not use the generated API client -- this route is not
 * part of the REST OpenAPI spec, and the probe must work even when the
 * caller has no API key yet.
 */
export async function probeMcpEndpoint(apiUrl: string, timeoutMs = 5000): Promise<McpProbeResult> {
  const base = apiUrl.replace(/\/+$/, '')
  const controller = new AbortController()
  const timer = setTimeout(() => controller.abort(), timeoutMs)
  try {
    const res = await fetch(`${base}/mcp/tools`, { signal: controller.signal })
    if (res.status === 404) {
      return { supported: false, reason: 'no /mcp/tools route -- this instance predates MCP support or the feature flag is off' }
    }
    if (!res.ok) {
      return { supported: false, reason: `unexpected status ${res.status}` }
    }
    const body = (await res.json()) as { groups?: Array<{ key: string; label: string }> }
    return { supported: true, groups: body.groups }
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error)
    return { supported: false, reason: message }
  } finally {
    clearTimeout(timer)
  }
}

/** The `initialize` an app sends first, with its key. Never follows a redirect, which would carry the key elsewhere. */
export function postInitialize(url: string, apiKey: string, timeoutMs: number): Promise<Response> {
  return fetch(url, {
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
}

/** What the instance says of a key: `unknown` when nothing it answered tells. */
export type McpKeyCheck = { state: 'accepted' | 'rejected' } | { state: 'unknown'; reason: string }

/**
 * Whether the MCP endpoint at `url` accepts `apiKey`. Only a 401 is a key it
 * does not know (deleted, expired, or from before the instance was set up
 * again): a 403, a 5xx or no answer at all says nothing about the key.
 */
export async function checkMcpKey(url: string, apiKey: string, timeoutMs = 10_000): Promise<McpKeyCheck> {
  try {
    const response = await postInitialize(url, apiKey, timeoutMs)
    await response.body?.cancel().catch(() => undefined)
    if (response.ok) return { state: 'accepted' }
    if (response.status === 401) return { state: 'rejected' }
    return { state: 'unknown', reason: `the instance answered ${response.status}` }
  } catch (error) {
    return { state: 'unknown', reason: error instanceof Error ? error.message : String(error) }
  }
}
