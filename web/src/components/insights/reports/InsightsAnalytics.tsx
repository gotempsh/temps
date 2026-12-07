// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Navigate, Route, Routes } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { AiCost } from './AiCost'
import { IncidentImpact } from './IncidentImpact'
import { Retention } from './Retention'
import { WhatChanged } from './WhatChanged'

/** `analytics/insights/*`: the reports that answer one question each. */
export default function InsightsAnalytics({
  project,
}: {
  project: ProjectResponse
}) {
  return (
    <Routes>
      <Route index element={<Navigate to="what-changed" replace />} />
      <Route path="what-changed" element={<WhatChanged project={project} />} />
      <Route
        path="incident-impact"
        element={<IncidentImpact project={project} />}
      />
      <Route path="retention" element={<Retention project={project} />} />
      <Route path="ai-cost" element={<AiCost project={project} />} />
    </Routes>
  )
}
