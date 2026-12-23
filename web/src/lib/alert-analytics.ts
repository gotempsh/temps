// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AlertSeriesSource } from '@/api/client/types.gen'

/** The signals an alert form offers. */
export type AlertSignal = 'metric' | 'logs' | 'visitors' | 'conversions'

export function isAnalyticsSignal(
  signal: string
): signal is 'visitors' | 'conversions' {
  return signal === 'visitors' || signal === 'conversions'
}

/** The form signal a stored rule's source reads as. */
export function signalOfSource(source: AlertSeriesSource): AlertSignal {
  if (source.kind === 'analytics') return source.series
  return source.kind
}

/** The source a submitted form asks for. */
export function sourceOfForm(data: {
  signal: AlertSignal
  saved_search_id: number | null
  goal_id: number | null
}): AlertSeriesSource {
  if (data.signal === 'logs' && data.saved_search_id != null)
    return { kind: 'logs', saved_search_id: data.saved_search_id }
  if (data.signal === 'visitors')
    return { kind: 'analytics', series: 'visitors', goal_id: null }
  if (data.signal === 'conversions')
    return { kind: 'analytics', series: 'conversions', goal_id: data.goal_id }
  return { kind: 'metric' }
}

/** The link that opens a new rule on visitors or one goal's conversions. */
export function analyticsAlertHref(
  projectSlug: string,
  goalId?: number
): string {
  const base = `/projects/${projectSlug}/metrics/alerts/new`
  return goalId === undefined
    ? `${base}?signal=visitors`
    : `${base}?signal=conversions&goal_id=${goalId}`
}

/**
 * The fields a `?signal=visitors` or `?signal=conversions&goal_id=4` link
 * prefills. Counts over the last hour: a five-minute window of visitors is
 * too small to say much on most sites. `null` when the link asks for neither.
 */
export function analyticsPrefill(params: URLSearchParams): {
  signal: 'visitors' | 'conversions'
  goal_id: number | null
  aggregation: 'count'
  window_secs: number
} | null {
  const signal = params.get('signal')
  if (signal === 'visitors')
    return {
      signal,
      goal_id: null,
      aggregation: 'count',
      window_secs: 3600,
    }
  if (signal === 'conversions') {
    const raw = params.get('goal_id')
    const goal = raw && /^\d+$/.test(raw) ? Number(raw) : null
    return { signal, goal_id: goal, aggregation: 'count', window_secs: 3600 }
  }
  return null
}

/** How the alert list names a rule's analytics source. */
export function analyticsSourceLabel(
  source: AlertSeriesSource,
  goalName: (id: number) => string | undefined
): string | null {
  if (source.kind !== 'analytics') return null
  if (source.series === 'visitors') return 'Visitors'
  const name = source.goal_id != null ? goalName(source.goal_id) : undefined
  return `Conversions: ${name ?? `goal #${source.goal_id ?? '?'}`}`
}
