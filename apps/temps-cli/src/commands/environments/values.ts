// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { client } from '../../lib/api-client.js'
import { getEnvironmentVariableValue, getEnvironmentVariableValues } from '../../api/sdk.gen.js'
import type { EnvironmentVariableResponse } from '../../api/types.gen.js'

/**
 * Resolve real plaintext values for a set of variables.
 *
 * The list endpoint deliberately masks every value as `***`. Plaintext comes
 * from the audited reveal: one request for all the regular values of the
 * project (or environment), recorded once with every key. Anything that
 * writes a .env file has to go through here, or it writes `KEY=***` over the
 * user's real config.
 *
 * A server that predates the bulk reveal answers 404, and then each value is
 * revealed through the per-key endpoint as before.
 *
 * Secrets are skipped by the caller (they have no readable value at all).
 * A failed reveal is reported, never silently substituted.
 */
export async function resolveEnvVarValues(
  projectId: number,
  vars: EnvironmentVariableResponse[],
  environmentId?: number
): Promise<{ resolved: Map<number, string>; failed: string[] }> {
  // Keyed by row id, not key: the same name can exist as separate rows in
  // separate environments, and keying by name would print one row's value
  // under the other's line.
  const resolved = new Map<number, string>()
  const failed: string[] = []
  if (vars.length === 0) return { resolved, failed }

  const bulk = await getEnvironmentVariableValues({
    client,
    path: { project_id: projectId },
    query: { environment_id: environmentId },
  })
  if (bulk.response?.status === 404) {
    return resolveEnvVarValuesOneByOne(projectId, vars, environmentId)
  }
  const revealed = new Map((bulk.data?.variables ?? []).map(v => [v.id, v.value]))
  for (const v of vars) {
    const value = bulk.error ? undefined : revealed.get(v.id)
    if (value === undefined) failed.push(v.key)
    else resolved.set(v.id, value)
  }
  return { resolved, failed }
}

/**
 * Reveal each value through the audited per-key endpoint: for one key, or
 * against a server without the bulk reveal.
 */
export async function resolveEnvVarValuesOneByOne(
  projectId: number,
  vars: EnvironmentVariableResponse[],
  environmentId?: number
): Promise<{ resolved: Map<number, string>; failed: string[] }> {
  const resolved = new Map<number, string>()
  const failed: string[] = []

  for (const v of vars) {
    const result = await getEnvironmentVariableValue({
      client,
      path: { project_id: projectId, key: v.key },
      query: { environment_id: environmentId, var_id: v.id },
    })
    if (result.error || !result.data) {
      failed.push(v.key)
      continue
    }
    resolved.set(v.id, result.data.value)
  }

  return { resolved, failed }
}
