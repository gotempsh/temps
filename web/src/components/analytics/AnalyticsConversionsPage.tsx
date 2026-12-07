// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useState } from 'react'
import { Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ConversionsCard } from '@/components/analytics/overview/ConversionsCard'
import { GoalFormPage } from './GoalFormPage'

const DAY_MS = 24 * 60 * 60 * 1000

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
 * `analytics/conversions`: the project's goals over the last 30 days, where
 * one is added. Unlike the overview it is reachable before any event has
 * arrived, so a link that says "Add a goal" lands where that is done.
 */
function ConversionsOverview({ project }: { project: ProjectResponse }) {
  // Fixed for the visit, so the stats query key does not change each render.
  const [range] = useState(() => {
    const end = new Date()
    return { start: new Date(end.getTime() - 30 * DAY_MS), end }
  })
  return (
    <ConversionsCard
      project={project}
      startDate={range.start}
      endDate={range.end}
      environment={undefined}
    />
  )
}
