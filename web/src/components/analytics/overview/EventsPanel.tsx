// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getEventsCountOptions } from '@/api/client/@tanstack/react-query.gen'
import { useWindowQuery } from '@/hooks/useWindowQuery'
import { Zap } from 'lucide-react'
import * as React from 'react'
import { useSearchParams } from 'react-router'
import { BreakdownList } from './BreakdownList'
import type { OverviewRange } from './useBreakdown'
import { buildAnalyticsEventUrl } from './viewAllUrl'

/** The custom events sent most; each row opens the event's page. */
export function EventsPanel({
  project,
  startDate,
  endDate,
  environment,
}: OverviewRange) {
  const [searchParams] = useSearchParams()
  const query = useWindowQuery({
    ...getEventsCountOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate ? startDate.toISOString() : '',
        end_date: endDate ? endDate.toISOString() : '',
        environment_id: environment,
      },
    }),
    enabled: !!startDate && !!endDate,
  })
  const rows = React.useMemo(
    () =>
      [...(query.data ?? [])]
        .sort((a, b) => b.count - a.count)
        .map((item) => ({
          key: item.event_name,
          label: item.event_name,
          icon: <Zap className="text-muted-foreground" />,
          count: item.count,
          percentage: item.percentage,
          href: buildAnalyticsEventUrl(
            project.slug,
            item.event_name,
            searchParams
          ),
        })),
    [query.data, project.slug, searchParams]
  )
  return (
    <BreakdownList
      noun="events"
      label="Events by count"
      isLoading={query.isLoading}
      isError={query.isError}
      onRetry={() => void query.refetch()}
      rows={rows}
    />
  )
}
