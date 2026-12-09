// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { AnalyticsGoalStats } from '@/api/client/types.gen'
import { Button } from '@/components/ui/button'
import { conversionsHref } from '@/lib/analytics-links'
import { formatRevenue } from '@/lib/conversions'
import { Plus, Target } from 'lucide-react'
import { Link, useSearchParams } from 'react-router'
import { BreakdownCard } from './BreakdownCard'
import { BreakdownList, BreakdownListSkeleton } from './BreakdownList'
import type { OverviewRange } from './useBreakdown'
import { useGoalStats } from './useOverviewKpis'
import { withAnalyticsRange } from './viewAllUrl'

/** The goals with the most converting visitors, largest first. */
function topGoals(goals: AnalyticsGoalStats[]): AnalyticsGoalStats[] {
  return [...goals].sort(
    (a, b) =>
      b.unique_conversions - a.unique_conversions ||
      b.conversion_rate - a.conversion_rate
  )
}

/**
 * The overview's Conversions card: the five goals with the most converting
 * visitors. Managing goals (edit, delete, alert, per-goal breakdown) is on
 * the conversions page "View all" opens.
 */
export function ConversionsSummaryCard({
  className,
  ...range
}: OverviewRange & { className?: string }) {
  const [searchParams] = useSearchParams()
  const stats = useGoalStats(range)
  const href = conversionsHref(range.project.slug)
  const goals = stats.data?.goals ?? []
  const rows = topGoals(goals).map((goal) => ({
    key: String(goal.goal_id),
    label: goal.name,
    icon: <Target className="text-muted-foreground" />,
    count: goal.unique_conversions,
    percentage: goal.conversion_rate,
    subtitle: goal.revenue
      ? formatRevenue(goal.revenue.total, goal.revenue.currency)
      : undefined,
  }))

  let content
  if (stats.isLoading) {
    content = <BreakdownListSkeleton />
  } else if (!stats.isError && goals.length === 0) {
    content = (
      <div className="space-y-3 px-1 py-1 text-sm text-muted-foreground">
        <p>
          No conversion goal is defined. A goal is an event or page that counts
          as success, such as a <code>signup</code> event.
        </p>
        <Button size="sm" asChild>
          <Link to={`${href}/new`}>
            <Plus className="size-4" aria-hidden="true" />
            Add goal
          </Link>
        </Button>
      </div>
    )
  } else {
    content = (
      <BreakdownList
        noun="conversions"
        label="Goals by converting visitors"
        isLoading={false}
        isError={stats.isError}
        onRetry={() => void stats.refetch()}
        rows={rows}
      />
    )
  }

  return (
    <BreakdownCard
      title="Conversions"
      measure="Converted"
      className={className}
      tabs={[
        {
          value: 'conversions',
          label: 'Conversions',
          icon: Target,
          viewAll: {
            href: withAnalyticsRange(href, searchParams),
            label: 'View all conversions',
          },
          content,
        },
      ]}
    />
  )
}
