// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentResponse, ProjectResponse } from '@/api/client'
import { ProjectOverview } from '@/components/project/ProjectOverview'
import { useProjectEnvironment } from './project-environment-context'

/**
 * Fed the environment chosen in the project bar instead of picking one itself.
 */
export function ProjectOverviewPage({
  project,
  lastDeployment,
}: {
  project: ProjectResponse
  lastDeployment?: DeploymentResponse
}) {
  const { selection } = useProjectEnvironment()
  return (
    <ProjectOverview
      project={project}
      lastDeployment={lastDeployment}
      environmentId={selection.environment?.id}
    />
  )
}
