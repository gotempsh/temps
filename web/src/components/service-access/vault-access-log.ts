// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Wording and filters for the vault access log: one row per request a
 * sandbox made through the credential proxy.
 */

import type { StatusTone } from '@temps-sdk/ds'
import type { VaultAccessEventResponse } from '@/api/client'

export const ACCESS_LOG_PAGE_SIZE = 20

export const OUTCOME_FILTERS = [
  { value: 'all', label: 'All outcomes' },
  { value: 'success', label: 'Allowed' },
  { value: 'denied', label: 'Refused' },
  { value: 'failure', label: 'Failed' },
] as const

export type OutcomeFilter = (typeof OUTCOME_FILTERS)[number]['value']

export const RANGE_FILTERS = [
  { value: '1h', label: 'Last hour', ms: 60 * 60 * 1000 },
  { value: '24h', label: 'Last 24 hours', ms: 24 * 60 * 60 * 1000 },
  { value: '7d', label: 'Last 7 days', ms: 7 * 24 * 60 * 60 * 1000 },
  { value: '30d', label: 'Last 30 days', ms: 30 * 24 * 60 * 60 * 1000 },
] as const

export type RangeFilter = (typeof RANGE_FILTERS)[number]['value']

export function parseOutcome(value: string | null): OutcomeFilter {
  return OUTCOME_FILTERS.some((option) => option.value === value)
    ? (value as OutcomeFilter)
    : 'all'
}

export function parseRange(value: string | null): RangeFilter {
  return RANGE_FILTERS.some((option) => option.value === value)
    ? (value as RangeFilter)
    : '24h'
}

/**
 * The start of a range, rounded down to the minute so the query key (and
 * the cached page) stays the same between renders within that minute.
 */
export function rangeSince(range: RangeFilter, now: number): string {
  const option = RANGE_FILTERS.find((candidate) => candidate.value === range)
  const start = now - (option?.ms ?? RANGE_FILTERS[1].ms)
  return new Date(Math.floor(start / 60_000) * 60_000).toISOString()
}

const ACTIONS: Record<string, string> = {
  'proxy.inject': 'Credential added',
  'proxy.response': 'Upstream answered',
  'proxy.deny': 'Request refused',
  'proxy.connect_denied': 'Connection refused',
  'proxy.egress_blocked': 'Destination blocked',
  'proxy.gateway_denied': 'Gateway refused',
  'proxy.tunnel': 'Tunnel opened',
  'proxy.tunnel_cut': 'Tunnel closed',
  'proxy.rate_limited': 'Rate limited',
  'proxy.quarantine': 'Cut off after refusals',
  'proxy.response_scrubbed': 'Response redacted',
  'access_log.dropped': 'Events not recorded',
}

/** A person's word for what the proxy did. Unknown actions show as-is. */
export function describeAction(action: string): string {
  return ACTIONS[action] ?? action
}

export function outcomeTone(event: VaultAccessEventResponse): StatusTone {
  if (event.outcome === 'denied') return 'warn'
  if (event.outcome === 'failure') return 'error'
  if (event.status != null && event.status >= 400) return 'warn'
  return 'ok'
}

export function outcomeLabel(event: VaultAccessEventResponse): string {
  if (event.status != null) return String(event.status)
  if (event.outcome === 'denied') return 'Refused'
  if (event.outcome === 'failure') return 'Failed'
  return 'Allowed'
}

/** `POST api.example.com/v1/messages`, or the host alone for a tunnel. */
export function describeRequest(event: VaultAccessEventResponse): string {
  if (event.action === 'access_log.dropped') {
    const count = event.detail.dropped_events
    return count
      ? `${count} events could not be recorded`
      : 'Some events could not be recorded'
  }
  const host = event.host?.replace(/:443$/, '') ?? ''
  const target = `${host}${event.path ?? ''}`
  return [event.method, target].filter(Boolean).join(' ') || '—'
}
