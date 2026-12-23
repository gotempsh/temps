// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  EventTimeline,
  OverviewSummaryResponse,
} from '@/api/client/types.gen'
import type { InsightTone } from '@/components/analytics/insights/types'
import { Button } from '@/components/ui/button'
import type { QuickFilter } from '@/hooks/useAnalyticsDateRange'
import { whatChangedWindow, type OverviewMetric } from '@/lib/overview-kpis'
import { cn } from '@/lib/utils'
import { Sparkles } from 'lucide-react'
import * as React from 'react'
import { Link } from 'react-router'
import { overviewHighlights } from './OverviewHighlights-shared'
import { useBreakdown, type OverviewRange } from './useBreakdown'

const TONE_DOT: Record<InsightTone, string> = {
  positive: 'bg-success',
  negative: 'bg-destructive',
  neutral: 'bg-muted-foreground/40',
}

/**
 * "What changed": one line under the chart with up to three findings, a
 * "Why?" link to the What changed report and "Ask AI". With nothing to say
 * it renders nothing.
 */
export function OverviewHighlights({
  project,
  startDate,
  endDate,
  environment,
  filter,
  comparison,
  summary,
  hourly,
  metric,
  onAskAi,
}: OverviewRange & {
  filter: QuickFilter
  comparison: string
  summary: OverviewSummaryResponse | undefined
  hourly: EventTimeline[] | undefined
  metric: OverviewMetric
  /** Opens the assistant on this range (`useOverviewAskAi`). */
  onAskAi: () => void
}) {
  const range = { project, startDate, endDate, environment }
  const channelsQuery = useBreakdown({ ...range, groupBy: 'channel' })
  const countriesQuery = useBreakdown({ ...range, groupBy: 'country' })
  const channels = React.useMemo(
    () =>
      (channelsQuery.data?.items ?? []).map((item) => ({
        value: item.value || 'Direct',
        count: item.count,
      })),
    [channelsQuery.data]
  )
  const countries = React.useMemo(
    () =>
      (countriesQuery.data?.items ?? []).map((item) => ({
        value: item.value || 'Unknown',
        count: item.count,
      })),
    [countriesQuery.data]
  )
  const channelTotal = channelsQuery.data?.total
  const countryTotal = countriesQuery.data?.total
  const rangeHours =
    startDate && endDate
      ? (endDate.getTime() - startDate.getTime()) / 3_600_000
      : 0

  const insights = React.useMemo(
    () =>
      overviewHighlights({
        summary,
        comparison,
        hourly,
        metric,
        rangeHours,
        channels,
        countries,
        channelTotal,
        countryTotal,
      }),
    [
      summary,
      comparison,
      hourly,
      metric,
      rangeHours,
      channels,
      countries,
      channelTotal,
      countryTotal,
    ]
  )

  if (insights.length === 0) return null

  const whyWindow = whatChangedWindow(filter)
  return (
    <div className="flex flex-col gap-2 border-t px-4 py-2.5 sm:flex-row sm:items-center sm:justify-between">
      <ul
        aria-label="What changed"
        className="flex min-w-0 flex-col gap-1 sm:flex-row sm:flex-wrap sm:gap-x-5"
      >
        {insights.map((insight, index) => (
          <li
            key={insight.id}
            className={cn(
              'flex min-w-0 items-baseline gap-2 text-sm',
              index >= 2 && 'max-sm:hidden'
            )}
          >
            <span
              className={cn(
                'size-1.5 shrink-0 -translate-y-0.5 rounded-full',
                TONE_DOT[insight.tone]
              )}
              aria-hidden="true"
            />
            <span className="min-w-0 break-words">{insight.title}</span>
            {insight.value && (
              <span className="shrink-0 font-semibold tabular-nums">
                {insight.value}
              </span>
            )}
          </li>
        ))}
      </ul>
      <div className="flex shrink-0 items-center justify-between gap-3 sm:justify-end">
        {whyWindow && (
          <Link
            to={`/projects/${project.slug}/analytics/insights/what-changed?metric=visitors&window=${whyWindow}`}
            aria-label="Why did it change? Open What changed"
            className="text-sm text-primary hover:text-primary/80"
          >
            Why?
          </Link>
        )}
        <Button
          variant="outline"
          size="sm"
          className="h-7 gap-1.5"
          onClick={onAskAi}
          title="Ask AI about these changes"
        >
          <Sparkles className="size-4 shrink-0" aria-hidden="true" />
          <span className="max-sm:sr-only">Ask AI</span>
        </Button>
      </div>
    </div>
  )
}
