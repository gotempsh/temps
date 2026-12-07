// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQueryClient } from '@tanstack/react-query'
import {
  getExperimentQueryKey,
  getExperimentResultsQueryKey,
  listExperimentsQueryKey,
} from '@/api/client/@tanstack/react-query.gen'
import { queryKeyPrefix } from '@/lib/refresh'

/** Re-read an experiment, its results and the lists, after it changed. */
export function useInvalidateExperiment(projectId: number) {
  const queryClient = useQueryClient()
  return () => {
    const scope = { path: { project_id: projectId } }
    for (const queryKey of [
      queryKeyPrefix(getExperimentQueryKey, scope),
      queryKeyPrefix(getExperimentResultsQueryKey, scope),
      queryKeyPrefix(listExperimentsQueryKey, scope),
    ])
      void queryClient.invalidateQueries({ queryKey })
  }
}
