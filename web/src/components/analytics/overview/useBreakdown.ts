// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import {
  getEventsCountOptions,
  getPropertyBreakdownOptions,
} from '@/api/client/@tanstack/react-query.gen'
import type {
  GetPropertyBreakdownData,
  ProjectResponse,
} from '@/api/client/types.gen'
import { useWindowQuery } from '@/hooks/useWindowQuery'

/** What every overview panel needs to ask for its rows. */
export interface OverviewRange {
  project: ProjectResponse
  startDate: Date | undefined
  endDate: Date | undefined
  environment: number | undefined
}

type BreakdownQuery = NonNullable<GetPropertyBreakdownData['query']>
type BreakdownFilters = Pick<
  BreakdownQuery,
  | 'filter_channel'
  | 'filter_country'
  | 'filter_region'
  | 'filter_browser'
  | 'filter_os'
  | 'filter_referrer'
>

/** How many rows an overview card shows; "View all" has the rest. */
export const OVERVIEW_ROWS = 5

/**
 * The one property-breakdown query of the overview: visitors per value, ten
 * of them. Its key is the same for every caller asking for the same
 * dimension, so the card and the "What changed" line share one request.
 */
export function useBreakdown({
  project,
  startDate,
  endDate,
  environment,
  groupBy,
  filters,
  enabled = true,
}: OverviewRange & {
  groupBy: string
  filters?: BreakdownFilters
  enabled?: boolean
}) {
  return useWindowQuery({
    ...getPropertyBreakdownOptions({
      path: { project_id: project.id },
      query: {
        start_date: startDate ? startDate.toISOString() : '',
        end_date: endDate ? endDate.toISOString() : '',
        group_by: groupBy,
        environment_id: environment,
        aggregation_level: 'visitors',
        limit: 10,
        ...filters,
      },
    }),
    enabled: enabled && !!startDate && !!endDate,
  })
}

/**
 * The custom events sent in the range. One key for the Events card and the
 * page, which asks whether a range without visits still has events.
 */
export function useEventsCount({
  project,
  startDate,
  endDate,
  environment,
}: OverviewRange) {
  return useWindowQuery({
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
}

/**
 * The share of each value, of the breakdown's total when it has one, else of
 * the listed rows, largest first.
 */
export function rankBreakdown(
  data:
    | { items: { value?: string | null; count: number }[]; total?: number }
    | undefined
): { value: string; count: number; percentage: number }[] {
  if (!data) return []
  const listed = data.items.reduce((sum, item) => sum + item.count, 0)
  const total = data.total && data.total > 0 ? data.total : listed
  return [...data.items]
    .sort((a, b) => b.count - a.count)
    .map((item) => ({
      value: item.value ?? '',
      count: item.count,
      percentage: total > 0 ? (item.count / total) * 100 : 0,
    }))
}
