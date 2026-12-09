// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { Activity } from 'lucide-react'
import { PageHeader, PageState, fmtDateTime, useUrlState } from '@temps-sdk/ds'
import { getChangeImpactOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ImpactComparisonTable } from '@/components/insights/ImpactComparisonTable'
import { ReadFailure } from '@/components/ui/read-failure'
import { impactParams } from './impact-params'

/** `analytics/insights/impact?change_kind=…`: opened from a saved insight. */
export function ImpactReport({ project }: { project: ProjectResponse }) {
  const { state } = useUrlState<
    'change_kind' | 'change_id' | 'at' | 'window_hours' | 'goal_id' | 'metrics'
  >()
  const params = impactParams(state)
  const report = useQuery({
    ...getChangeImpactOptions({
      path: { project_id: project.id },
      query: params ?? { change_kind: 'instant' },
    }),
    enabled: !!params,
  })
  let body
  if (!params) {
    body = (
      <PageState
        variant="empty"
        icon={Activity}
        title="No change to compare around"
        description="Open an impact from a saved insight, a deployment or an alarm."
      />
    )
  } else if (report.error) {
    body = (
      <ReadFailure
        resource="Impact"
        error={report.error}
        onRetry={() => void report.refetch()}
        retrying={report.isFetching}
      />
    )
  } else {
    body = (
      <div className="space-y-3">
        {report.data ? (
          <p className="text-sm text-muted-foreground">
            {report.data.change.label} · {fmtDateTime(report.data.change.at)} ·{' '}
            {report.data.window_hours} h before and after
          </p>
        ) : null}
        <ImpactComparisonTable
          comparisons={report.data?.comparisons ?? []}
          unavailable={report.data?.unavailable ?? []}
          projectSlug={project.slug}
          isLoading={report.isLoading}
        />
      </div>
    )
  }
  return (
    <div className="w-full min-w-0 space-y-6">
      <PageHeader headingLevel="h2" title="Impact" />
      {body}
    </div>
  )
}
