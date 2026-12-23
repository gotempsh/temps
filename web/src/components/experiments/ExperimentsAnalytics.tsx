// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { Route, Routes } from 'react-router'
import { FlaskConical } from 'lucide-react'
import { PageState } from '@temps-sdk/ds'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ExperimentDetail } from './ExperimentDetail'
import { ExperimentForm } from './ExperimentForm'
import { ExperimentsList } from './ExperimentsList'

/** `analytics/experiments/*` */
export default function ExperimentsAnalytics({
  project,
}: {
  project: ProjectResponse
}) {
  // Experiments compare a flag's variants, and a monitoring-only project
  // has no feature flags.
  if (project.source_type === 'external')
    return (
      <PageState
        variant="empty"
        icon={FlaskConical}
        title="Experiments need feature flags"
        description="This project only receives monitoring data, so it has no flags to compare. Experiments run on projects Temps hosts."
      />
    )
  return (
    <Routes>
      <Route index element={<ExperimentsList project={project} />} />
      <Route path="new" element={<ExperimentForm project={project} />} />
      <Route
        path=":experimentId"
        element={<ExperimentDetail project={project} />}
      />
      <Route
        path=":experimentId/edit"
        element={<ExperimentForm project={project} />}
      />
    </Routes>
  )
}
