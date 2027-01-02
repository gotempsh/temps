// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'
import { ProjectDeployments } from '@/components/project/ProjectDeployments'
import { useProjectEnvironment } from './project-environment-context'

/**
 * Fed the environment chosen in the project bar instead of picking one itself.
 * Keyed by the selection so paging starts fresh when the environment changes.
 */
export function ProjectDeploymentsPage({
  project,
}: {
  project: ProjectResponse
}) {
  const { selection } = useProjectEnvironment()
  const environmentId = selection.all ? undefined : selection.environment?.id
  return (
    <ProjectDeployments
      key={environmentId ?? 'all'}
      project={project}
      environmentId={environmentId}
    />
  )
}
