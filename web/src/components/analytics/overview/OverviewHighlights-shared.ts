// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EventTimeline,
  OverviewSummaryResponse,
} from '@/api/client/types.gen'
import {
  deriveBreakdownInsights,
  deriveBurstInsight,
  deriveKpiChangeInsight,
  deriveReturnRateInsight,
} from '@/components/analytics/insights/derive'
import type { Insight } from '@/components/analytics/insights/types'
import {
  OVERVIEW_METRIC_LABELS,
  type OverviewMetric,
} from '@/lib/overview-kpis'

/** How many findings the line holds before it becomes a panel. */
export const MAX_HIGHLIGHTS = 3

/**
 * The findings the overview leads with, in this order: a tile that moved,
 * a burst in the chart, then where visitors came from and how often they
 * return. Everything comes from data already on the page.
 */
export function overviewHighlights({
  summary,
  comparison,
  hourly,
  metric,
  rangeHours,
  channels,
  countries,
  channelTotal,
  countryTotal,
}: {
  summary: OverviewSummaryResponse | undefined
  comparison: string
  hourly: EventTimeline[] | undefined
  metric: OverviewMetric
  rangeHours: number
  channels: { value: string; count: number }[]
  countries: { value: string; count: number }[]
  /** Each breakdown's count over every value, not only the rows listed. */
  channelTotal?: number
  countryTotal?: number
}): Insight[] {
  const found: Insight[] = []
  if (summary) {
    const visitors = deriveKpiChangeInsight({
      label: 'Visitors',
      current: summary.current.visitors,
      previous: summary.previous.visitors,
      comparison,
    })
    if (visitors) found.push(visitors)
  }
  const burst = deriveBurstInsight(
    hourly ?? [],
    rangeHours,
    OVERVIEW_METRIC_LABELS[metric].toLowerCase()
  )
  if (burst) found.push(burst)
  found.push(
    ...deriveBreakdownInsights({
      rows: channels,
      total: channelTotal,
      singular: 'channel',
      plural: 'channels',
      flavor: 'acquisition',
    }).slice(0, 1),
    ...deriveBreakdownInsights({
      rows: countries,
      total: countryTotal,
      singular: 'country',
      plural: 'countries',
      flavor: 'geo',
    }).slice(0, 1)
  )
  if (summary) {
    const returning = deriveReturnRateInsight(
      summary.current.visitors,
      summary.current.sessions
    )
    if (returning) found.push(returning)
  }
  return found.slice(0, MAX_HIGHLIGHTS)
}
