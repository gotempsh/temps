// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type {
  CreateEnvironmentVariableRequest,
  UpdateEnvironmentVariableRequest,
} from '../api/types.gen.js'
import { getErrorMessage } from './api-client.js'

/** What a bulk import of environment variables did, per variable. */
export interface EnvImportCounts {
  created: number
  updated: number
  skipped: number
  failed: number
}

/**
 * One SDK call's outcome. The generated client resolves with `error` set
 * instead of throwing when the server answers with an error status, so a
 * caller that only catches would count a refused variable as written.
 */
export interface SdkOutcome {
  error?: unknown
}

/**
 * The writes an import makes. `create` makes a variable linked to
 * `environmentIds` only, not inherited by other preview environments (an
 * import never opts a value into previews). `update` links the variable to
 * `environmentIds`, replaces its value and keeps its own preview setting.
 */
export interface EnvImportApi {
  create: (key: string, value: string, environmentIds: ReadonlyArray<number>) => Promise<SdkOutcome>
  update: (
    id: number,
    key: string,
    value: string,
    environmentIds: ReadonlyArray<number>,
    includeInPreview: boolean,
  ) => Promise<SdkOutcome>
}

/**
 * The import's writes as SDK requests: a new variable is not inherited by
 * preview environments it is not linked to (never opted in on the user's
 * behalf), and an update keeps the variable's own preview setting.
 */
export function envImportRequests(
  projectId: number,
  sdk: {
    create: (request: {
      path: { project_id: number }
      body: CreateEnvironmentVariableRequest
    }) => Promise<SdkOutcome>
    update: (request: {
      path: { project_id: number; var_id: number }
      body: UpdateEnvironmentVariableRequest
    }) => Promise<SdkOutcome>
  },
): EnvImportApi {
  return {
    create: (key, value, environmentIds) =>
      sdk.create({
        path: { project_id: projectId },
        body: { key, value, environment_ids: [...environmentIds], include_in_preview: false },
      }),
    update: (id, key, value, environmentIds, includeInPreview) =>
      sdk.update({
        path: { project_id: projectId, var_id: id },
        body: { key, value, environment_ids: [...environmentIds], include_in_preview: includeInPreview },
      }),
  }
}

/** A variable the project already has, as the list endpoint returns it. */
export interface ExistingEnvVar {
  id: number
  key: string
  environments: ReadonlyArray<{ id: number; name: string }>
  include_in_preview: boolean
}

/** An environment selected for the import. */
export interface ImportTarget {
  id: number
  is_preview: boolean
}

type ExistingMatch =
  | { kind: 'none' }
  | { kind: 'same'; variable: ExistingEnvVar }
  | { kind: 'partial'; variable: ExistingEnvVar }
  | { kind: 'project-wide'; variable: ExistingEnvVar }

/**
 * How an import of `key` into the selected environments `target` relates to
 * the variables the project already has under that name:
 *
 * - `same`: one is linked to exactly the selected environments; it is the
 *   variable to update (or skip without `--overwrite`).
 * - `partial`: one shares only some of them; ambiguous, so nothing is written.
 * - `project-wide`: one has no environment links. It supplies every selected
 *   non-preview environment, and a selected preview environment only when it
 *   is included in previews (see `projectWideReaches`). Without `--overwrite`
 *   a variable is created for just the selected environments it does not
 *   reach, and nothing if it reaches them all; with it, a variable for all the
 *   selected environments is created next to it. The project-wide value is
 *   never changed and stays for every other environment.
 * - `none`: only variables in other environments, or none at all; a new
 *   variable is created. A production value is never overwritten or
 *   unlinked by a push to staging.
 */
function matchExisting(
  key: string,
  existing: ReadonlyArray<ExistingEnvVar>,
  target: ReadonlySet<number>,
): ExistingMatch {
  let partial: ExistingEnvVar | undefined
  let projectWide: ExistingEnvVar | undefined
  for (const variable of existing) {
    if (variable.key !== key) continue
    const linked = variable.environments.map(environment => environment.id)
    if (linked.length === 0) {
      projectWide = variable
      continue
    }
    const shared = linked.filter(id => target.has(id)).length
    if (shared === 0) continue
    if (shared === target.size && linked.length === target.size) return { kind: 'same', variable }
    partial = variable
  }
  if (partial) return { kind: 'partial', variable: partial }
  if (projectWide) return { kind: 'project-wide', variable: projectWide }
  return { kind: 'none' }
}

/**
 * Whether a project-wide variable (no environment links) is part of
 * `environment`'s configuration. The server gives it to every non-preview
 * environment, and to a preview environment only when it is included in
 * previews.
 */
function projectWideReaches(variable: ExistingEnvVar, environment: ImportTarget): boolean {
  return !environment.is_preview || variable.include_in_preview
}

/**
 * The names the server accepts for a project variable: ASCII letters, digits,
 * `_`, `.` and `-`, not starting with a digit, at most 255 characters.
 */
const ENV_VAR_NAME = /^[A-Za-z_.-][A-Za-z0-9_.-]{0,254}$/

/** Whether `key` is a name the server would accept. */
export function isValidEnvVarName(key: string): boolean {
  return ENV_VAR_NAME.test(key)
}

/** The error a call ended with, whether it was thrown or returned. */
async function callError(call: () => Promise<SdkOutcome>): Promise<unknown> {
  try {
    const outcome = await call()
    return outcome?.error ?? undefined
  } catch (e) {
    return e ?? 'Unknown error'
  }
}

/**
 * Create or update each variable in `environments` (at least one), counting
 * a variable as written only when the server accepted it. How an existing
 * variable of the same name is treated is described at `matchExisting`. Each
 * refusal is reported through `onFailure` with the server's reason.
 */
export async function applyEnvVariables(
  variables: Record<string, string>,
  existing: ReadonlyArray<ExistingEnvVar>,
  overwrite: boolean,
  environments: ReadonlyArray<ImportTarget>,
  api: EnvImportApi,
  onFailure: (message: string) => void,
): Promise<EnvImportCounts> {
  const counts: EnvImportCounts = { created: 0, updated: 0, skipped: 0, failed: 0 }

  if (environments.length === 0) {
    // An empty selection would create project-wide variables, which every
    // non-preview environment inherits; never the result of an empty prompt.
    throw new Error('Select at least one environment to import into')
  }
  const environmentIds = [...new Set(environments.map(environment => environment.id))]
  const target = new Set(environmentIds)
  let invalidNames = 0
  for (const [key, value] of Object.entries(variables)) {
    // A line-based .env parser turns each line of a multi-line value into a
    // "name" holding part of that value (a password in a JSON blob, say).
    // Such a name is never sent and never printed: the server's refusal would
    // quote it, and so would our message.
    if (!isValidEnvVarName(key)) {
      invalidNames++
      continue
    }
    const match = matchExisting(key, existing, target)
    if (match.kind === 'partial') {
      const names = match.variable.environments.map(environment => environment.name).join(', ')
      onFailure(
        `Not changed ${key}: it already exists in ${names}, which only partly matches the selected ` +
          'environments. Push to exactly those environments, or change it with `temps envs vars`.',
      )
      counts.failed++
      continue
    }
    let createFor = environmentIds
    if (match.kind === 'project-wide' && !overwrite) {
      // Keep the project-wide value where it applies; a selected preview
      // environment it does not reach would otherwise end up without the
      // variable while the import reports it as present.
      const projectWide = match.variable
      createFor = environments
        .filter(environment => !projectWideReaches(projectWide, environment))
        .map(environment => environment.id)
      if (createFor.length === 0) {
        counts.skipped++
        continue
      }
    }
    const current = match.kind === 'same' ? match.variable : undefined
    if (current && !overwrite) {
      counts.skipped++
      continue
    }
    const error = current
      ? await callError(() => api.update(current.id, key, value, environmentIds, current.include_in_preview))
      : await callError(() => api.create(key, value, createFor))
    if (error !== undefined) {
      onFailure(`Failed to ${current ? 'update' : 'create'} ${key}: ${getErrorMessage(error)}`)
      counts.failed++
    } else if (current) {
      counts.updated++
    } else {
      counts.created++
    }
  }

  if (invalidNames > 0) {
    counts.failed += invalidNames
    onFailure(
      `Skipped ${invalidNames} line(s) whose name is not a valid variable name (A-Z, a-z, 0-9, _, ., -). ` +
        'The names are not shown: they may hold part of a multi-line value. ' +
        'Write multi-line values on one line, or set them with `temps env set`.',
    )
  }

  return counts
}
