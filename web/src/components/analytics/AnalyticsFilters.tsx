// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { getEnvironmentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ProjectResponse } from '@/api/client/types.gen'
import { useBarPicksEnvironment } from '@/components/project-frame/use-environment-filter'
import { DateTimeRange } from '@/components/ui/date-time-range'
import { RefreshButton } from '@/components/ui/refresh-button'
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select'
import {
  getDateRangeFromFilter,
  type QuickFilter,
} from '@/hooks/useAnalyticsDateRange'
import { useQuery, type QueryKey } from '@tanstack/react-query'
import type * as React from 'react'
import type { DateRange } from 'react-day-picker'

export interface AnalyticsFiltersProps {
  project: ProjectResponse
  activeFilter: QuickFilter
  dateRange: DateRange | undefined
  selectedEnvironment: number | undefined
  onFilterChange: (filter: QuickFilter) => void
  onDateRangeChange: (range: DateRange | undefined) => void
  onEnvironmentChange: (environment: number | undefined) => void
  /**
   * The queries the page shows; with them the bar offers Refresh (see
   * `RefreshButton`). Leave out on a page that should offer only the filters.
   */
  refreshQueryKeys?: readonly QueryKey[]
  /** Moves a relative range to now before refreshing (`useAdvancingDateRange`'s `advance`). */
  onRefresh?: () => void
  /** Extra page-level actions rendered after the refresh button. */
  actions?: React.ReactNode
  /** Extra controls rendered next to the environment selector, on the left side. */
  leftActions?: React.ReactNode
}

const RANGE_PRESETS = {
  lasthour: '1h',
  '6hours': '6h',
  '24hours': '1d',
  '7days': '7d',
} as const

/** The range picker's value for a quick filter, or a custom range. */
function dateTimeRangeValue(
  activeFilter: QuickFilter,
  dateRange: DateRange | undefined
) {
  const { startDate, endDate } = getDateRangeFromFilter({
    quickFilter: activeFilter,
    dateRange,
  })
  return {
    from: (startDate ?? new Date()).toISOString(),
    to: (endDate ?? new Date()).toISOString(),
    preset:
      RANGE_PRESETS[activeFilter as keyof typeof RANGE_PRESETS] ?? 'custom',
  }
}

export function AnalyticsFilters({
  project,
  activeFilter,
  dateRange,
  selectedEnvironment,
  onFilterChange,
  onDateRangeChange,
  onEnvironmentChange,
  refreshQueryKeys,
  onRefresh,
  actions,
  leftActions,
}: AnalyticsFiltersProps) {
  // In a project the bar above picks the environment; a second picker here
  // would disagree with it.
  const barPicksEnvironment = useBarPicksEnvironment()
  const { data: environments } = useQuery({
    ...getEnvironmentsOptions({
      path: {
        project_id: project.id,
      },
    }),
    enabled: !barPicksEnvironment,
  })

  return (
    <div className="flex flex-wrap items-center justify-between gap-2">
      <div className="flex flex-wrap items-center gap-2">
        {leftActions}
        {!barPicksEnvironment && (
          <Select
            value={selectedEnvironment?.toString()}
            onValueChange={(value) =>
              onEnvironmentChange(value ? parseInt(value) : undefined)
            }
          >
            <SelectTrigger aria-label="Environment" className="w-[200px]">
              <SelectValue placeholder="All environments" />
            </SelectTrigger>
            <SelectContent>
              {environments?.map((env) => (
                <SelectItem key={env.id} value={env.id.toString()}>
                  {env.name}
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        )}
      </div>

      <div className="flex flex-wrap items-center gap-2">
        <div className="flex flex-wrap items-center gap-2">
          {refreshQueryKeys ? (
            <RefreshButton queryKeys={refreshQueryKeys} onRefresh={onRefresh} />
          ) : null}
          {actions}
          <DateTimeRange
            value={dateTimeRangeValue(activeFilter, dateRange)}
            onChange={(range) => {
              if (range.preset === 'custom') {
                onDateRangeChange({
                  from: new Date(range.from),
                  to: new Date(range.to),
                })
              } else {
                const filters = {
                  '1h': 'lasthour',
                  '6h': '6hours',
                  '1d': '24hours',
                  '7d': '7days',
                } as const
                onFilterChange(filters[range.preset])
              }
            }}
          />
        </div>
      </div>
    </div>
  )
}
