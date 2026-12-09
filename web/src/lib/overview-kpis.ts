// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The analytics overview's headline numbers and their change against the
 * previous period of the same length. Pure: no queries, no React.
 */

import { QUICK_FILTERS, type QuickFilter } from '@/hooks/useAnalyticsDateRange'

/** The metrics the trend chart can draw, as kept in `?metric=`. */
export const OVERVIEW_METRICS = ['visitors', 'sessions', 'page_views'] as const
export type OverviewMetric = (typeof OVERVIEW_METRICS)[number]

export const OVERVIEW_METRIC_LABELS: Record<OverviewMetric, string> = {
  visitors: 'Visitors',
  sessions: 'Sessions',
  page_views: 'Page views',
}

/** `?metric=` read leniently: anything unknown is visitors. */
export function parseOverviewMetric(value: string | null): OverviewMetric {
  return (OVERVIEW_METRICS as readonly string[]).includes(value ?? '')
    ? (value as OverviewMetric)
    : 'visitors'
}

/** The `hourly-visits` aggregation level that draws `metric`. */
export function metricToAggregation(
  metric: OverviewMetric
): 'visitors' | 'sessions' | 'events' {
  return metric === 'page_views' ? 'events' : metric
}

/** The window of the same length that ends where `[start, end)` begins. */
export function previousWindow(
  start: Date,
  end: Date
): { start: Date; end: Date } {
  return {
    start: new Date(start.getTime() - (end.getTime() - start.getTime())),
    end: new Date(start.getTime()),
  }
}

/** Which way is good for a number: more visitors, fewer bounces. */
export type Better = 'up' | 'down'

/**
 * A change against the previous period. Counts change in percent, rates
 * (already percentages) in percentage points.
 */
export type KpiChange =
  | { kind: 'none' }
  | { kind: 'new' }
  | {
      kind: 'delta'
      direction: 'up' | 'down' | 'flat'
      /** Absolute size: percent for counts, points for rates. */
      amount: number
      unit: 'percent' | 'points'
      better: Better
    }

export function kpiChange({
  current,
  previous,
  unit = 'percent',
  better = 'up',
}: {
  current: number | null | undefined
  previous: number | null | undefined
  unit?: 'percent' | 'points'
  better?: Better
}): KpiChange {
  if (current == null || previous == null) return { kind: 'none' }
  if (unit === 'points') {
    const amount = current - previous
    return {
      kind: 'delta',
      direction: Math.abs(amount) < 0.05 ? 'flat' : amount > 0 ? 'up' : 'down',
      amount: Math.abs(amount),
      unit,
      better,
    }
  }
  if (previous === 0) return current === 0 ? { kind: 'none' } : { kind: 'new' }
  const percent = ((current - previous) / previous) * 100
  return {
    kind: 'delta',
    direction: Math.round(percent) === 0 ? 'flat' : percent > 0 ? 'up' : 'down',
    amount: Math.abs(percent),
    unit,
    better,
  }
}

export type ChangeTone = 'good' | 'bad' | 'neutral'

export interface FormattedChange {
  /** What the badge shows next to its arrow: "12%", "1.2 pt", "New". */
  text: string
  direction: 'up' | 'down' | 'flat' | 'new'
  tone: ChangeTone
  /** The whole change in words, for `title` and screen readers. */
  description: string
}

function formatAmount(amount: number, unit: 'percent' | 'points'): string {
  if (unit === 'points') return `${amount.toFixed(1)} pt`
  return amount >= 10 || amount === 0
    ? `${Math.round(amount)}%`
    : `${amount.toFixed(1)}%`
}

/**
 * The change as the tile shows it, or `null` when there is nothing to show
 * (both periods empty, or a value missing). `comparison` names the previous
 * period: "the previous 24 hours".
 */
export function formatChange(
  change: KpiChange,
  comparison: string
): FormattedChange | null {
  if (change.kind === 'none') return null
  if (change.kind === 'new') {
    return {
      text: 'New',
      direction: 'new',
      tone: 'neutral',
      description: `new, none in ${comparison}`,
    }
  }
  const text = formatAmount(change.amount, change.unit)
  if (change.direction === 'flat') {
    return {
      text: change.unit === 'points' ? '0.0 pt' : '0%',
      direction: 'flat',
      tone: 'neutral',
      description: `unchanged from ${comparison}`,
    }
  }
  const good =
    (change.direction === 'up') === (change.better === 'up') ? 'good' : 'bad'
  return {
    text,
    direction: change.direction,
    tone: good,
    description: `${change.direction} ${text.replace(' pt', ' points')} versus ${comparison}`,
  }
}

const PRESET_COMPARISON: Partial<Record<QuickFilter, string>> = {
  lasthour: 'the previous hour',
  '6hours': 'the previous 6 hours',
  '24hours': 'the previous 24 hours',
  '7days': 'the previous 7 days',
  '30days': 'the previous 30 days',
  today: 'the same span before today',
  yesterday: 'the day before',
}

/** The previous period in words, for the change badges and the caption. */
export function comparisonLabel(
  filter: QuickFilter,
  start: Date | undefined,
  end: Date | undefined
): string {
  const preset = PRESET_COMPARISON[filter]
  if (preset && filter !== 'custom') return preset
  if (!start || !end) return 'the previous period'
  const hours = Math.round((end.getTime() - start.getTime()) / 3_600_000)
  if (hours <= 0) return 'the previous period'
  if (hours < 48) return `the previous ${hours} hour${hours === 1 ? '' : 's'}`
  const days = Math.round(hours / 24)
  return `the previous ${days} days`
}

/**
 * The What changed report's `window` (hours) for a preset range; `undefined`
 * for a range the report has no window for, where the link is left out.
 */
export function whatChangedWindow(
  filter: QuickFilter
): '1' | '6' | '24' | '168' | undefined {
  switch (filter) {
    case 'lasthour':
      return '1'
    case '6hours':
      return '6'
    case '24hours':
      return '24'
    case '7days':
      return '168'
    default:
      return undefined
  }
}

/** "No visits in the last 24 hours" for the empty-range state. */
export function rangePhrase(filter: QuickFilter): string {
  switch (filter) {
    case 'lasthour':
      return 'in the last hour'
    case '6hours':
      return 'in the last 6 hours'
    case '24hours':
      return 'in the last 24 hours'
    case '7days':
      return 'in the last 7 days'
    case '30days':
      return 'in the last 30 days'
    case 'today':
      return 'today'
    case 'yesterday':
      return 'yesterday'
    default:
      return 'in this range'
  }
}

/** A count for a tile: exact up to 10,000, compact above ("12.9K"). */
export function formatKpiCount(value: number, compact = false): string {
  if (!compact || Math.abs(value) < 10_000) return value.toLocaleString()
  return new Intl.NumberFormat(undefined, {
    notation: 'compact',
    maximumFractionDigits: 1,
  }).format(value)
}

/** A percentage for a rate tile: "27.8%". */
export function formatRatePercent(value: number): string {
  return `${value.toFixed(1)}%`
}

/** The preset a zoom replaced, `24hours` when the URL names none. */
export function presetBeforeZoom(value: string | null): QuickFilter {
  const preset = QUICK_FILTERS.find(
    (filter) => filter.value === value && filter.value !== 'custom'
  )
  return preset?.value ?? '24hours'
}

/**
 * The URL change that undoes a chart zoom: back to the preset it replaced,
 * with the zoom's own parameters cleared.
 */
export function zoomResetPatch(beforeZoom: string | null) {
  return {
    filter: presetBeforeZoom(beforeZoom),
    from: undefined,
    to: undefined,
    before_zoom: undefined,
  }
}
