// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { exportBreakdownCsv } from '@/api/client/sdk.gen'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ExportCsvButton } from '@/components/insights/ExportCsvButton'
import { SaveInsightButton } from '@/components/insights/SaveInsightButton'
import { DIMENSIONS, type DimensionKey } from './DimensionList-shared'
import {
  breakdownAggregation,
  breakdownColumn,
  breakdownCustomEventsOnly,
  breakdownWindowDays,
} from './breakdown-export'

/** "Export CSV" and "Save" for a breakdown page's dimension and range. */
export function BreakdownActions({
  project,
  dimension,
  startDate,
  endDate,
  environmentId,
}: {
  project: ProjectResponse
  dimension: DimensionKey
  startDate: Date | undefined
  endDate: Date | undefined
  environmentId: number | undefined
}) {
  const column = breakdownColumn(dimension)
  if (!column) return null
  const aggregation = breakdownAggregation(dimension)
  const customEventsOnly = breakdownCustomEventsOnly(dimension) || undefined
  return (
    <div className="flex flex-wrap justify-end gap-2">
      <ExportCsvButton
        fallbackName={`${dimension}.csv`}
        run={() =>
          exportBreakdownCsv({
            path: { project_id: project.id },
            query: {
              group_by: column,
              aggregation_level: aggregation,
              start: startDate?.toISOString(),
              end: endDate?.toISOString(),
              environment_id: environmentId,
              custom_events_only: customEventsOnly,
            },
            parseAs: 'blob',
            throwOnError: true,
          })
        }
      />
      <SaveInsightButton
        projectId={project.id}
        defaultName={`${DIMENSIONS[dimension].title} breakdown`}
        definition={{
          kind: 'breakdown',
          group_by: column,
          aggregation_level: aggregation,
          environment_id: environmentId ?? null,
          window_days: breakdownWindowDays(startDate, endDate),
          custom_events_only: customEventsOnly ?? null,
        }}
      />
    </div>
  )
}
