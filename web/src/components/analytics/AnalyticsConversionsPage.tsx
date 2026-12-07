// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useMemo } from 'react'
import { Route, Routes, useSearchParams } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ConversionsCard } from '@/components/analytics/overview/ConversionsCard'
import { useEnvironmentFilter } from '@/components/project-frame/use-environment-filter'
import { useAdvancingDateRange } from '@/hooks/useAdvancingDateRange'
import { dateFilterFromParams } from '@/hooks/useAnalyticsDateRange'
import { GoalFormPage } from './GoalFormPage'

/**
 * `analytics/conversions/*`: the goals, and the page that adds or edits
 * one.
 */
export function AnalyticsConversionsPage({
  project,
}: {
  project: ProjectResponse
}) {
  return (
    <Routes>
      <Route index element={<ConversionsOverview project={project} />} />
      <Route path="new" element={<GoalFormPage project={project} />} />
      <Route path=":goalId/edit" element={<GoalFormPage project={project} />} />
    </Routes>
  )
}

/**
 * `analytics/conversions`: the project's goals over the range in the URL
 * (the overview's "View all" carries its own), the last 30 days without
 * one, where a goal is added. Unlike the overview it is reachable before any
 * event has arrived, so a link that says "Add a goal" lands where that is
 * done.
 */
function ConversionsOverview({ project }: { project: ProjectResponse }) {
  const [searchParams] = useSearchParams()
  const filter = searchParams.get('filter') ?? '30days'
  const from = searchParams.get('from')
  const to = searchParams.get('to')
  const dateFilter = useMemo(
    () => dateFilterFromParams(filter, from, to),
    [filter, from, to]
  )
  const { startDate, endDate } = useAdvancingDateRange(dateFilter)
  const [environment] = useEnvironmentFilter()
  return (
    <ConversionsCard
      project={project}
      startDate={startDate}
      endDate={endDate}
      environment={environment}
    />
  )
}
