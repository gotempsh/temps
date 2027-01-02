// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'
import { EnvironmentsTabsView } from '@/pages/EnvironmentsTabsView'
import { useProjectEnvironment } from './project-environment-context'

/**
 * Fed the environment chosen in the project bar instead of picking one itself.
 */
export function ProjectEnvironmentsPage({
  project,
}: {
  project: ProjectResponse
}) {
  const { selection } = useProjectEnvironment()
  return (
    <EnvironmentsTabsView
      project={project}
      selectedEnvironmentId={selection.environment?.id}
    />
  )
}
