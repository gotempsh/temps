// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { IncidentMetric, IncidentSource } from '@/api/client/types.gen'
import { fmtMinorMoney, fmtRelativeChange } from '@/lib/insights-format'

/** The incident a report reads, from its URL; null when it names none. */
export function incidentParams(state: {
  source?: string
  id?: string
  start?: string
  end?: string
}):
  | { source: Exclude<IncidentSource, 'window'>; id: number }
  | { source: 'window'; start: string; end: string }
  | null {
  if (state.source === 'alarm' || state.source === 'uptime_incident') {
    const id = Number(state.id)
    return Number.isSafeInteger(id) && id > 0
      ? { source: state.source, id }
      : null
  }
  if (state.source === 'window' && state.start && state.end) {
    const start = Date.parse(state.start)
    const end = Date.parse(state.end)
    if (Number.isFinite(start) && Number.isFinite(end) && end > start)
      return { source: 'window', start: state.start, end: state.end }
  }
  return null
}

export function incidentImpactHref(
  projectSlug: string,
  source: Exclude<IncidentSource, 'window'>,
  id: number
): string {
  return `/projects/${projectSlug}/analytics/insights/incident-impact?source=${source}&id=${id}`
}

export const INCIDENT_METRIC_LABEL: Record<IncidentMetric['metric'], string> = {
  visitors: 'Visitors',
  conversions: 'Conversions',
  revenue: 'Revenue',
}

/** A metric's value in its unit: visitors, converted visitors or money. */
export function fmtIncidentValue(
  metric: IncidentMetric,
  value: number | null | undefined
): string {
  if (value === null || value === undefined) return '—'
  if (metric.unit === 'minor_units')
    return fmtMinorMoney(value, metric.currency ?? 'USD')
  return Math.round(value).toLocaleString('en-US')
}

/**
 * "usually 88 · −12.0%", only when there is a baseline to judge against: a
 * metric without enough earlier weeks says so in its verdict, and a
 * "usual" value beside it would contradict that.
 */
export function usualLine(metric: IncidentMetric): string | null {
  if (
    metric.verdict === 'not_enough_data' ||
    metric.baseline_mean === null ||
    metric.baseline_mean === undefined
  )
    return null
  const usual = `usually ${fmtIncidentValue(metric, metric.baseline_mean)}`
  return metric.relative_change === null || metric.relative_change === undefined
    ? usual
    : `${usual} · ${fmtRelativeChange(metric.relative_change)}`
}

/** "≈ 120 fewer than usual" from the shortfall against the baseline. */
export function shortfallLine(metric: IncidentMetric): string | null {
  if (metric.verdict === 'not_enough_data') return null
  const gap = metric.estimated_shortfall
  if (gap === null || gap === undefined || Math.round(gap) === 0) return null
  const amount = fmtIncidentValue(metric, Math.abs(gap))
  if (metric.unit === 'minor_units')
    return gap > 0
      ? `≈ ${amount} less than usual`
      : `≈ ${amount} more than usual`
  return gap > 0
    ? `≈ ${amount} fewer than usual`
    : `≈ ${amount} more than usual`
}

export function durationLabel(minutes: number): string {
  if (minutes < 60) return `${Math.round(minutes)} min`
  const hours = Math.floor(minutes / 60)
  const rest = Math.round(minutes % 60)
  return rest ? `${hours} h ${rest} min` : `${hours} h`
}

/** How many earlier weeks the baseline drew on, as a short fact. */
export function baselineWeeksLabel(weeks: number): string {
  if (weeks <= 0) return 'No earlier week yet'
  return weeks === 1 ? '1 earlier week' : `${weeks} earlier weeks`
}

/**
 * What went wrong reading a metric, when the server reports a failure
 * (`failed: …`) rather than something to set up; `null` otherwise.
 */
export function failureDetail(reason: string): string | null {
  return reason.startsWith('failed:') ? reason.slice(7).trim() : null
}
