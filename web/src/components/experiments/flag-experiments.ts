// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { listExperimentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  ExperimentResponse,
  FlagResponse,
} from '@/api/client/types.gen'

/** Each flag's running experiment, by flag key (one can run per flag). */
export function runningByFlag(
  experiments: ExperimentResponse[] | undefined
): Map<string, ExperimentResponse> {
  const map = new Map<string, ExperimentResponse>()
  for (const e of experiments ?? [])
    if (e.status === 'running' || e.status === 'stopping')
      map.set(e.flag_key, e)
  return map
}

/** The project's running experiments, read once for the whole flags table. */
export function useRunningExperiments(projectId: number) {
  const query = useQuery(
    listExperimentsOptions({
      path: { project_id: projectId },
      query: { status: 'running', page_size: 100 },
    })
  )
  return runningByFlag(query.data?.items)
}

/**
 * The flag's most recent stopped experiment that replaced its rules, if it
 * is newer than any later change worth mentioning.
 */
export function lastReplacing(
  experiments: ExperimentResponse[] | undefined,
  flagKey: string
): ExperimentResponse | undefined {
  return (experiments ?? [])
    .filter(
      (e) =>
        e.flag_key === flagKey &&
        (e.status === 'stopped' || e.status === 'completed') &&
        (e.replaced_rules?.length ?? 0) > 0
    )
    .sort((a, b) => (b.stopped_at ?? '').localeCompare(a.stopped_at ?? ''))[0]
}

/**
 * The flag's settings in some environment were saved after `at`, so what
 * a stop set then may no longer be what it serves.
 */
export function flagChangedSince(flag: FlagResponse, at: string): boolean {
  const since = Date.parse(at)
  return flag.environments.some((e) => Date.parse(e.updated_at) > since)
}
