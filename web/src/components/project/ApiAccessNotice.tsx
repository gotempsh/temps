// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { DeploymentApiFeature, ProjectResponse } from '@/api/client'
import { getDeploymentApiAccessOptions } from '@/api/client/@tanstack/react-query.gen'
import { Alert, AlertDescription } from '@/components/ui/alert'
import { Button } from '@/components/ui/button'
import { API_FEATURES, featuresCutOff } from '@/lib/deployment-api-access'
import { useQuery } from '@tanstack/react-query'
import { TriangleAlert } from 'lucide-react'
import { Link } from 'react-router'

/** Says so when the project's apps may not use `feature` of the Temps API. */
export function ApiAccessNotice({
  project,
  feature,
}: {
  project: Pick<ProjectResponse, 'id' | 'slug'>
  feature: DeploymentApiFeature
}) {
  const { data: access } = useQuery(
    getDeploymentApiAccessOptions({ path: { project_id: project.id } })
  )
  if (!access || featuresCutOff(access, [feature]).length === 0) return null
  return (
    <Alert variant="warning">
      <TriangleAlert className="h-4 w-4" />
      <AlertDescription className="flex flex-wrap items-center justify-between gap-3">
        <span>
          This project&apos;s apps have no access to{' '}
          {API_FEATURES[feature].label}. Allow it, then deploy again.
        </span>
        <Button asChild size="sm" variant="outline">
          <Link to={`/projects/${project.slug}/settings/deployment-tokens`}>
            Manage access
          </Link>
        </Button>
      </AlertDescription>
    </Alert>
  )
}
