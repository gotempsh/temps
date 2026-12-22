// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { QueryClient } from '@tanstack/react-query'
import type { StatusTone } from '@temps-sdk/ds'
import type { AgentKeyResponse, AgentProxyStatus } from '@/api/client'
import { invalidateApiKeyQueries } from '@/lib/api-key-queries'

const DAY_MS = 24 * 60 * 60 * 1000

/** The longest an agent key may live; the server refuses anything later. */
export const AGENT_KEY_MAX_DAYS = 90

export const AGENT_KEY_EXPIRY_PRESETS = ['7d', '30d', '90d'] as const
export type AgentKeyExpiryPreset = (typeof AGENT_KEY_EXPIRY_PRESETS)[number]
export const DEFAULT_AGENT_KEY_EXPIRY: AgentKeyExpiryPreset = '90d'

export const AGENT_KEY_EXPIRY_LABELS: Record<AgentKeyExpiryPreset, string> = {
  '7d': '7 days',
  '30d': '30 days',
  '90d': '90 days',
}

/**
 * Slack taken off a preset, so a browser clock a little ahead of the server
 * does not turn "90 days" into a request the server refuses as too far out.
 */
const CLOCK_SLACK_MS = 5 * 60 * 1000

function utcDate(date: Date): string {
  return date.toISOString().split('T')[0]
}

/** The `expires_at` to send for a preset. */
export function agentKeyExpiryFromPreset(
  preset: AgentKeyExpiryPreset,
  now: Date = new Date()
): string {
  const days = Number.parseInt(preset, 10)
  return new Date(now.getTime() + days * DAY_MS - CLOCK_SLACK_MS).toISOString()
}

/**
 * The latest date a custom expiry may use. A date means 00:00 UTC that day,
 * which is never later than `now + 90 days` when it is that day's date.
 */
export function agentKeyMaxDate(now: Date = new Date()): string {
  return utcDate(new Date(now.getTime() + AGENT_KEY_MAX_DAYS * DAY_MS))
}

/** Whether a picked date (`YYYY-MM-DD`) is a valid agent key expiry. */
export function agentKeyDateAllowed(
  date: string,
  earliest: string,
  now: Date = new Date()
): boolean {
  return date !== '' && date >= earliest && date <= agentKeyMaxDate(now)
}

/**
 * The badge for an agent key. A revoked key stays revoked even when its
 * expiry has also passed: revocation is what the admin did.
 */
export function agentKeyStatus(
  key: Pick<AgentKeyResponse, 'active' | 'expires_at'>,
  now: number = Date.now()
): { tone: StatusTone; label: string } {
  if (!key.active) return { tone: 'idle', label: 'Revoked' }
  const expiresAt = key.expires_at ? Date.parse(key.expires_at) : Number.NaN
  if (!Number.isNaN(expiresAt) && expiresAt <= now)
    return { tone: 'error', label: 'Expired' }
  return { tone: 'ok', label: 'Active' }
}

/** Whether an agent can start a session through the proxy right now. */
export function proxyReady(status: AgentProxyStatus | undefined): boolean {
  return !!status && status.enabled && status.listening && !status.reason
}

export const AGENT_PROXY_SETTINGS_PATH = '/settings/vault-agent-proxy'

/** The API key page, opened on the agent key form. */
export const AGENT_KEY_CREATE_PATH = '/settings/keys/new?type=agent'

export function agentKeysPath(vaultId: string): string {
  return `/vault/vaults/${encodeURIComponent(vaultId)}?tab=agent-keys`
}

export function issueAgentKeyPath(vaultId: string): string {
  return `/vault/vaults/${encodeURIComponent(vaultId)}/agent-keys/new`
}

/**
 * Refresh what issuing or revoking an agent key changes: the vault's agent
 * keys, the vault sessions (revoking ends them) and the caller's general key
 * list, where an agent key also appears.
 */
export function invalidateAgentKeyQueries(client: QueryClient) {
  return Promise.all([
    client.invalidateQueries({ queryKey: [{ _id: 'listAgentKeys' }] }),
    client.invalidateQueries({
      queryKey: [{ _id: 'listAccessSessionsGeneral' }],
    }),
    invalidateApiKeyQueries(client),
  ])
}
