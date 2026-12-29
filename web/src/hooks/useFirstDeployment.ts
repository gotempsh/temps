// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProjectResponse } from '@/api/client'
import { getProjectDeploymentsOptions } from '@/api/client/@tanstack/react-query.gen'
import {
  awaitsFirstDeployment,
  firstDeployment,
} from '@/lib/deployment-progress'
import { projectDeploymentsRefetchInterval } from '@/lib/recent-deployments'
import { useQuery } from '@tanstack/react-query'

/** The Deployments page's own first page, so the two share one request. */
const FIRST_PAGE = { page: 1, per_page: 10, environment_id: undefined }

/**
 * The deployment that introduces a new project (see `firstDeployment`).
 * Followed while there is one, slower once it has settled: another client may
 * pause, resume or replace it. A project past that is read once.
 */
export function useFirstDeployment(
  project: Pick<ProjectResponse, 'id' | 'hosting' | 'source_type'>
) {
  const query = useQuery({
    ...getProjectDeploymentsOptions({
      path: { id: project.id },
      query: FIRST_PAGE,
    }),
    // Temps never deploys an app hosted elsewhere.
    enabled:
      project.hosting !== 'external' && project.source_type !== 'external',
    retry: false,
    refetchInterval: ({ state }) =>
      !state.data || awaitsFirstDeployment(state.data)
        ? projectDeploymentsRefetchInterval(state.data?.deployments)
        : false,
  })
  return {
    isPending: query.isPending,
    deployment: firstDeployment(query.data),
  }
}
