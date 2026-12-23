// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Bookmark } from 'lucide-react'
import { useSearchParams } from 'react-router'
import { toast } from 'sonner'
import { exportBreakdownCsv } from '@/api/client/sdk.gen'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ExportCsvButton } from '@/components/insights/ExportCsvButton'
import { SaveInsightButton } from '@/components/insights/SaveInsightButton'
import { Button } from '@/components/ui/button'
import { DIMENSIONS, type DimensionKey } from './DimensionList-shared'
import {
  breakdownAggregation,
  breakdownColumn,
  breakdownCustomEventsOnly,
  breakdownLimit,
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
  const [searchParams] = useSearchParams()
  const column = breakdownColumn(dimension)
  if (!column) return null
  const limit = breakdownLimit(searchParams.get('limit'))
  const windowDays = breakdownWindowDays(startDate, endDate)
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
              limit,
            },
            parseAs: 'blob',
            throwOnError: true,
          })
        }
      />
      {windowDays === null ? (
        <Button
          variant="outline"
          size="sm"
          onClick={() =>
            toast.info(
              'Saved breakdowns cover whole days. Pick a range of at least one day to save this one.'
            )
          }
        >
          <Bookmark className="mr-2 size-4" aria-hidden />
          Save
        </Button>
      ) : (
        <SaveInsightButton
          projectId={project.id}
          defaultName={`${DIMENSIONS[dimension].title} breakdown`}
          definition={{
            kind: 'breakdown',
            group_by: column,
            aggregation_level: aggregation,
            environment_id: environmentId ?? null,
            window_days: windowDays,
            custom_events_only: customEventsOnly ?? null,
            limit: limit ?? null,
          }}
        />
      )}
    </div>
  )
}
