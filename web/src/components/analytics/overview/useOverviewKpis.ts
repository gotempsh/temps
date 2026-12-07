// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getAnalyticsGoalStatsOptions,
  getAnalyticsOverviewSummaryOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  AnalyticsGoalStats,
  AnalyticsGoalStatsResponse,
} from '@/api/client/types.gen'
import { useSearchParams } from 'react-router'
import { useWindowQuery } from '@/hooks/useWindowQuery'
import { conversionsHref } from '@/lib/analytics-links'
import { formatRevenue } from '@/lib/conversions'
import {
  formatChange,
  formatKpiCount,
  formatRatePercent,
  kpiChange,
  previousWindow,
  type FormattedChange,
  type OverviewMetric,
} from '@/lib/overview-kpis'
import type { OverviewRange } from './useBreakdown'
import { withAnalyticsRange } from './viewAllUrl'

export type KpiId =
  OverviewMetric | 'bounce_rate' | 'conversion_rate' | 'revenue'

/** A link under a tile's value: "Signup · View", "Add goal". */
export interface KpiLink {
  text: string
  href: string
  label: string
}

export interface KpiTile {
  id: KpiId
  label: string
  /** The value as shown at `sm` and up; "—" when there is none. */
  display: string
  /** The value below `sm`, compact ("12.9K"). */
  compact: string
  /** The exact value, for `title`. */
  exact: string
  change: FormattedChange | null
  /** A muted line under the value ("31% returning", a goal's name). */
  hint?: string
  link?: KpiLink
  /** Set on the tiles that pick the chart's series. */
  metric?: OverviewMetric
}

/**
 * Goal stats for a window. The Conversions card and the Conversion rate
 * tile call it with the same range, so they share one request.
 */
export function useGoalStats(
  { project, startDate, endDate, environment }: OverviewRange,
  enabled = true
) {
  return useWindowQuery({
    ...getAnalyticsGoalStatsOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate?.toISOString() ?? '',
        end_date: endDate?.toISOString() ?? '',
        environment_id: environment,
      },
    }),
    enabled: enabled && !!startDate && !!endDate,
  })
}

function countTile(
  id: OverviewMetric,
  label: string,
  current: number | undefined,
  previous: number | undefined,
  comparison: string
): KpiTile {
  const known = current !== undefined
  return {
    id,
    label,
    metric: id,
    display: known ? formatKpiCount(current) : '—',
    compact: known ? formatKpiCount(current, true) : '—',
    exact: known ? current.toLocaleString() : 'No value',
    change: known
      ? formatChange(kpiChange({ current, previous }), comparison)
      : null,
  }
}

function rateTile(
  id: 'bounce_rate' | 'conversion_rate',
  label: string,
  current: number | null | undefined,
  previous: number | null | undefined,
  better: 'up' | 'down',
  comparison: string
): KpiTile {
  const shown = current == null ? '—' : formatRatePercent(current)
  return {
    id,
    label,
    display: shown,
    compact: shown,
    exact: current == null ? 'No value' : shown,
    change: formatChange(
      kpiChange({ current, previous, unit: 'points', better }),
      comparison
    ),
  }
}

/** The goal whose revenue in the window is largest, if any carried one. */
export function topRevenueGoal(
  goals: AnalyticsGoalStats[]
): AnalyticsGoalStats | undefined {
  return goals
    .filter((goal) => goal.revenue && goal.revenue.total > 0)
    .sort((a, b) => (b.revenue?.total ?? 0) - (a.revenue?.total ?? 0))[0]
}

/**
 * The overview's tiles: visitors, sessions, page views, bounce rate and
 * conversion rate, plus revenue when a goal carried some, each with its
 * change against the previous period of the same length.
 */
export function useOverviewKpis(range: OverviewRange & { comparison: string }) {
  const { project, startDate, endDate, environment, comparison } = range
  const [searchParams] = useSearchParams()
  const enabled = !!startDate && !!endDate
  const summary = useWindowQuery({
    ...getAnalyticsOverviewSummaryOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate?.toISOString() ?? '',
        end_date: endDate?.toISOString() ?? '',
        environment_id: environment,
      },
    }),
    enabled,
  })
  const goals = useGoalStats(range)
  const previous =
    startDate && endDate ? previousWindow(startDate, endDate) : undefined
  const hasGoals = (goals.data?.goals.length ?? 0) > 0
  const previousGoals = useGoalStats(
    {
      project,
      environment,
      startDate: previous?.start,
      endDate: previous?.end,
    },
    hasGoals
  )

  const current = summary.data?.current
  const before = summary.data?.previous
  const tiles: KpiTile[] = [
    countTile(
      'visitors',
      'Visitors',
      current?.visitors,
      before?.visitors,
      comparison
    ),
    countTile(
      'sessions',
      'Sessions',
      current?.sessions,
      before?.sessions,
      comparison
    ),
    countTile(
      'page_views',
      'Page views',
      current?.page_views,
      before?.page_views,
      comparison
    ),
    rateTile(
      'bounce_rate',
      'Bounce rate',
      current?.bounce_rate,
      before?.bounce_rate,
      'down',
      comparison
    ),
  ]
  if (summary.data && summary.data.current.visitors > 0) {
    const returning = Math.round(
      (summary.data.returning_visitors / summary.data.current.visitors) * 100
    )
    tiles[0].hint = `${returning}% returning`
  }

  // A change only from two windows that both loaded for this range: while a
  // moved window loads, one of them still shows the range before it, and a
  // previous window still loading (or failed) is unknown, not zero.
  const goalsSettled =
    goals.isSuccess &&
    previousGoals.isSuccess &&
    !goals.isPlaceholderData &&
    !previousGoals.isPlaceholderData
  tiles.push(
    conversionTile(
      project.slug,
      searchParams,
      goals.data,
      previousGoals.data,
      goalsSettled,
      comparison
    )
  )
  const revenue = revenueTile(
    goals.data,
    previousGoals.data,
    goalsSettled,
    project.slug,
    comparison
  )
  if (revenue) tiles.push(revenue)

  return {
    tiles,
    summary,
    goals,
    /** The window loaded and nobody visited. */
    noVisits:
      summary.data !== undefined &&
      !summary.isPlaceholderData &&
      summary.data.current.visitors === 0,
    isLoading: summary.isLoading,
    isError: summary.isError,
    retry: () => {
      void summary.refetch()
      if (goals.isError) void goals.refetch()
    },
  }
}

function conversionTile(
  slug: string,
  searchParams: URLSearchParams,
  goals: AnalyticsGoalStatsResponse | undefined,
  previousGoals: AnalyticsGoalStatsResponse | undefined,
  settled: boolean,
  comparison: string
): KpiTile {
  const href = conversionsHref(slug)
  const goal = goals?.goals[0]
  if (!goal) {
    return {
      ...rateTile(
        'conversion_rate',
        'Conversion rate',
        null,
        null,
        'up',
        comparison
      ),
      link: goals
        ? {
            text: 'Add goal',
            href: `${href}/new`,
            label: 'Add a conversion goal',
          }
        : undefined,
    }
  }
  const before = previousGoals?.goals.find((g) => g.goal_id === goal.goal_id)
  const tile = rateTile(
    'conversion_rate',
    'Conversion rate',
    goal.conversion_rate,
    settled ? before?.conversion_rate : null,
    'up',
    comparison
  )
  return {
    ...tile,
    hint: goal.name,
    link: {
      text: 'View',
      // The conversions page defaults to 30 days: open it on this range.
      href: withAnalyticsRange(href, searchParams),
      label: `View conversions of ${goal.name}`,
    },
  }
}

function revenueTile(
  goals: AnalyticsGoalStatsResponse | undefined,
  previousGoals: AnalyticsGoalStatsResponse | undefined,
  settled: boolean,
  slug: string,
  comparison: string
): KpiTile | undefined {
  // One goal's revenue, never a sum: two goals can match the same event,
  // and their currencies can differ.
  const goal = topRevenueGoal(goals?.goals ?? [])
  if (!goal?.revenue) return undefined
  const { total, currency } = goal.revenue
  const before = previousGoals?.goals.find(
    (g) => g.goal_id === goal.goal_id
  )?.revenue
  // No revenue before is a start from zero; another currency compares with
  // nothing.
  const previousTotal = !settled
    ? undefined
    : !before
      ? 0
      : before.currency === currency
        ? before.total
        : undefined
  const shown = formatRevenue(total, currency)
  return {
    id: 'revenue',
    label: 'Revenue',
    display: shown,
    compact: shown,
    exact: shown,
    change: formatChange(
      kpiChange({
        current: total,
        previous: previousTotal,
      }),
      comparison
    ),
    hint: goal.name,
    link: {
      text: 'View',
      href: `/projects/${slug}/revenue`,
      label: 'View revenue',
    },
  }
}
