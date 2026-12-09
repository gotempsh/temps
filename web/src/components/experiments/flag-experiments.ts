// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { useQuery } from '@tanstack/react-query'
import { listExperimentsOptions } from '@/api/client/@tanstack/react-query.gen'
import type { ExperimentResponse, FlagResponse } from '@/api/client/types.gen'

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
 * Whether the flag was edited after `stopped` set it to serve its control.
 *
 * An environment the stop wrote is compared with what the stop left there
 * (no rules, the override on, the control's value), not by its
 * `updated_at`: the stop records `stopped_at` before it writes the flag, so
 * its own writes are always later. An environment it did not write is
 * edited when it was saved after the stop.
 */
export function flagEditedAfterStop(
  flag: FlagResponse,
  stopped: ExperimentResponse
): boolean {
  if (!stopped.stopped_at) return false
  const since = Date.parse(stopped.stopped_at)
  const control = flag.variants.find((v) => v.key === stopped.control_variant)
  const written = new Set(
    (stopped.replaced_rules ?? []).map((r) => r.environment_id)
  )
  for (const id of written) {
    const env = flag.environments.find((e) => e.environment_id === id)
    if (!env || !control || !servesOnly(env, control.value)) return true
  }
  return flag.environments.some(
    (e) => !written.has(e.environment_id) && Date.parse(e.updated_at) > since
  )
}

/** The environment serves `value` to everyone: no rules, override on. */
function servesOnly(
  env: FlagResponse['environments'][number],
  value: unknown
): boolean {
  return (
    env.enabled &&
    env.rules_valid &&
    env.rules.length === 0 &&
    sameJson(env.value, value)
  )
}

function sameJson(a: unknown, b: unknown): boolean {
  if (a === b) return true
  if (typeof a !== 'object' || typeof b !== 'object' || !a || !b) return false
  if (Array.isArray(a) !== Array.isArray(b)) return false
  const ka = Object.keys(a)
  const kb = Object.keys(b)
  return (
    ka.length === kb.length &&
    ka.every(
      (k) =>
        Object.prototype.hasOwnProperty.call(b, k) &&
        sameJson(
          (a as Record<string, unknown>)[k],
          (b as Record<string, unknown>)[k]
        )
    )
  )
}
