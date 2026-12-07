// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Gauge } from 'lucide-react'
import { useState } from 'react'
import { DataTable, type DataTableColumn, Status } from '@temps-sdk/ds'
import {
  comparePageSpeedConversionOptions,
  listAnalyticsGoalsOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type { PageSpeedConversion } from '@/api/client/types.gen'
import { InsightUnavailable } from '@/components/insights/InsightUnavailable'
import { useInsightsCapabilities } from '@/components/insights/useInsightsCapabilities'
import { pageSpeedVerdict } from '@/components/insights/verdict'
import { clampToDays } from '@/components/funnel/funnel-drop-off'
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from '@/components/ui/card'
import { ReadFailure } from '@/components/ui/read-failure'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import { fmtInterval, fmtPointChange, fmtRatio } from '@/lib/insights-format'

/** The comparison reads at most this many days of the page's range. */
export const PAGE_SPEED_MAX_DAYS = 90

const EXAMPLE =
  '/pricing: 4.1% of visitors with a fast load sign up, 2.3% with a slow one.'

function isNoGoal(error: unknown): boolean {
  return (error as { status?: number } | null)?.status === 422
}

/** What the LCP and rate columns say, under the page name on a phone. */
function narrowRates(p: PageSpeedConversion): string {
  const lcp =
    p.lcp_p75_ms == null ? null : `LCP ${(p.lcp_p75_ms / 1000).toFixed(1)} s`
  const rates = `fast ${fmtRatio(p.fast_conversion_rate)}, slow ${fmtRatio(p.slow_conversion_rate)}`
  return lcp ? `${lcp} · ${rates}` : rates
}

const columns: DataTableColumn<PageSpeedConversion>[] = [
  {
    key: 'page',
    header: 'Page',
    render: (p) => (
      <div className="min-w-0">
        <span className="font-mono text-xs [overflow-wrap:anywhere]">
          {p.pathname}
        </span>
        <p className="text-xs text-muted-foreground @xl:hidden">
          {fmtPointChange(p.difference)}
        </p>
        <p className="text-xs text-muted-foreground @md:hidden">
          {narrowRates(p)}
        </p>
      </div>
    ),
  },
  {
    key: 'visitors',
    header: 'Visitors',
    className: 'hidden @lg:table-cell',
    render: (p) => p.visitors.toLocaleString('en-US'),
  },
  {
    key: 'lcp',
    header: 'LCP p75',
    className: 'hidden @md:table-cell',
    render: (p) =>
      p.lcp_p75_ms == null ? '—' : `${(p.lcp_p75_ms / 1000).toFixed(1)} s`,
  },
  {
    key: 'fast',
    header: 'Fast rate',
    className: 'hidden @md:table-cell',
    render: (p) => (
      <span title={`${p.fast_visitors.toLocaleString('en-US')} visitors`}>
        {fmtRatio(p.fast_conversion_rate)}
      </span>
    ),
  },
  {
    key: 'slow',
    header: 'Slow rate',
    className: 'hidden @md:table-cell',
    render: (p) => (
      <span title={`${p.slow_visitors.toLocaleString('en-US')} visitors`}>
        {fmtRatio(p.slow_conversion_rate)}
      </span>
    ),
  },
  {
    key: 'difference',
    header: 'Difference',
    className: 'hidden @xl:table-cell',
    render: (p) => (
      <div className="tabular-nums">
        {fmtPointChange(p.difference)}
        {p.difference_lower != null && p.difference_upper != null ? (
          <p className="text-xs text-muted-foreground">
            {fmtInterval(p.difference_lower, p.difference_upper, 'ratio')}
          </p>
        ) : null}
      </div>
    ),
  },
  {
    key: 'verdict',
    header: 'Verdict',
    render: (p) => {
      const verdict = pageSpeedVerdict(p.verdict)
      return <Status tone={verdict.tone} label={verdict.label} />
    },
  },
]

/** "Speed and conversions" on the speed page: fast loads against slow ones. */
export function PageSpeedConversionCard({
  projectId,
  projectSlug,
  startDate,
  endDate,
}: {
  projectId: number
  projectSlug: string
  startDate: string
  endDate: string
}) {
  const [goalId, setGoalId] = useState<number | undefined>(undefined)
  const { capability } = useInsightsCapabilities(projectId)
  const feature = capability('page_speed_conversion')
  const blocked = feature ? !feature.ready : false
  const goals = useQuery({
    ...listAnalyticsGoalsOptions({
      path: { project_id: projectId },
      query: { page_size: 100 },
    }),
    enabled: !blocked,
  })
  const window = clampToDays(
    new Date(startDate),
    new Date(endDate),
    PAGE_SPEED_MAX_DAYS
  )
  const report = useQuery({
    ...comparePageSpeedConversionOptions({
      path: { project_id: projectId },
      query: { goal_id: goalId, start: window.start, end: window.end },
    }),
    enabled: !blocked,
  })
  const goalItems = goals.data?.items ?? []

  let body
  if (blocked || isNoGoal(report.error)) {
    body = (
      <InsightUnavailable
        size="compact"
        feature="page_speed_conversion"
        projectSlug={projectSlug}
        title="Is slow loading costing conversions?"
        icon={Gauge}
        reason={feature?.reason ?? 'No conversion goal is defined.'}
        supported={feature?.supported ?? true}
        example={EXAMPLE}
      />
    )
  } else if (report.error) {
    body = (
      <ReadFailure
        resource="Speed and conversions"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
        embedded
      />
    )
  } else if (report.data && report.data.pages.length === 0) {
    body = (
      <p className="py-4 text-sm text-muted-foreground">
        No page has an LCP measurement in this range.
      </p>
    )
  } else {
    body = (
      <div className="@container">
        <DataTable
          aria-label="Speed and conversions by page"
          columns={columns}
          rows={report.data?.pages ?? []}
          rowKey={(p) => p.pathname}
          isLoading={report.isLoading}
        />
      </div>
    )
  }

  return (
    <Card>
      <CardHeader className="flex flex-col gap-3 sm:flex-row sm:items-start sm:justify-between">
        <div className="space-y-1">
          <CardTitle className="text-base">Speed and conversions</CardTitle>
          {report.data ? (
            <CardDescription>
              Visitors converting on {report.data.goal_name}, fast loads (LCP ≤{' '}
              {(report.data.threshold_ms / 1000).toFixed(1)} s) against slow
              ones.
              {window.clamped ? ' Reads the last 90 days of this range.' : ''}
            </CardDescription>
          ) : null}
        </div>
        {goalItems.length > 1 ? (
          <Select
            value={String(goalId ?? report.data?.goal_id ?? '')}
            onValueChange={(value) => setGoalId(Number(value))}
          >
            <SelectTrigger className="w-full sm:w-[200px]" aria-label="Goal">
              <SelectValue placeholder="Goal" />
            </SelectTrigger>
            <SelectContent>
              {goalItems.map((goal) => (
                <SelectItem key={goal.id} value={String(goal.id)}>
                  {goal.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        ) : null}
      </CardHeader>
      <CardContent>{body}</CardContent>
    </Card>
  )
}
