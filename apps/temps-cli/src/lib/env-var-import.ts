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
 * import never opts a value into previews), and write-only when `isSecret`.
 * `update` links the variable to `environmentIds`, replaces its value and
 * keeps its own preview setting and secret flag.
 */
export interface EnvImportApi {
  create: (
    key: string,
    value: string,
    environmentIds: ReadonlyArray<number>,
    isSecret: boolean,
  ) => Promise<SdkOutcome>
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
    create: (key, value, environmentIds, isSecret) =>
      sdk.create({
        path: { project_id: projectId },
        body: {
          key,
          value,
          environment_ids: [...environmentIds],
          include_in_preview: false,
          is_secret: isSecret,
        },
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
  /** Write-only: its value is never returned or exported. */
  is_secret?: boolean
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

/**
 * With `--overwrite`, how an import of `key` into the selected environments
 * `target` relates to the variables the project already has under that name:
 *
 * - `same`: one is linked to exactly the selected environments; it is the
 *   variable to update.
 * - `partial`: one shares only some of them; ambiguous, so nothing is written.
 * - `none`: only project-wide variables, variables in other environments, or
 *   none at all; a variable for the selected environments is created next to
 *   them. A project-wide value is never changed and stays for every other
 *   environment, and a production value is never overwritten or unlinked by
 *   a push to staging.
 */
function matchExisting(
  key: string,
  existing: ReadonlyArray<ExistingEnvVar>,
  target: ReadonlySet<number>,
): ExistingMatch {
  let partial: ExistingEnvVar | undefined
  for (const variable of existing) {
    if (variable.key !== key) continue
    const linked = variable.environments.map(environment => environment.id)
    const shared = linked.filter(id => target.has(id)).length
    if (shared === 0) continue
    if (shared === target.size && linked.length === target.size) return { kind: 'same', variable }
    partial = variable
  }
  if (partial) return { kind: 'partial', variable: partial }
  return { kind: 'none' }
}

/**
 * Whether `variable` is part of `environment`'s configuration, as deployments
 * resolve it (`select_effective_environment_variables` in temps-deployments):
 * a variable reaches the environments it is linked to; one without links
 * reaches every non-preview environment; and a preview environment also gets
 * every variable included in previews, whichever environments it is linked to.
 */
function reaches(variable: ExistingEnvVar, environment: ImportTarget): boolean {
  if (variable.environments.some(linked => linked.id === environment.id)) return true
  if (environment.is_preview) return variable.include_in_preview
  return variable.environments.length === 0
}

/**
 * The selected environments no variable named `key` reaches yet. Without
 * `--overwrite` an import adds the value to exactly these, so a value an
 * environment already has, directly, project-wide or inherited as a preview,
 * is never replaced or shadowed, and a repeated import changes nothing.
 */
function environmentsWithout(
  key: string,
  existing: ReadonlyArray<ExistingEnvVar>,
  environments: ReadonlyArray<ImportTarget>,
): number[] {
  const sameKey = existing.filter(variable => variable.key === key)
  return environments
    .filter(environment => !sameKey.some(variable => reaches(variable, environment)))
    .map(environment => environment.id)
}

/**
 * Whether a variable the import creates for `key` must be write-only: when
 * any variable of that name is a secret. The new row overrides or sits next
 * to that credential (a project-wide secret, one a preview inherits), and a
 * readable copy would let anyone who can reveal ordinary variables export
 * it, `temps env pull` included.
 */
function mustStaySecret(key: string, existing: ReadonlyArray<ExistingEnvVar>): boolean {
  return existing.some(variable => variable.key === key && variable.is_secret === true)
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
 * a variable as written only when the server accepted it. Without
 * `overwrite`, existing variables are never changed: the value is added only
 * to the selected environments that do not have it yet
 * (`environmentsWithout`). With it, an existing variable of the same name is
 * treated as described at `matchExisting`. Each refusal is reported through
 * `onFailure` with the server's reason.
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
  // A name given twice (`-e production,production`) is one environment.
  const targets = [...new Map(environments.map(environment => [environment.id, environment])).values()]
  const environmentIds = targets.map(environment => environment.id)
  const target = new Set(environmentIds)
  let invalidNames = 0
  for (const [key, value] of Object.entries(variables)) {
    // A line-based .env parser turns each line of a multi-line value into a
    // "name" holding part of that value (a password in a JSON blob, say).
    // Such a name is never sent and never printed: the server's refusal would
    // quote it, and so would our message. A variable the project already has
    // under a name saved before these rules (`1LEGACY`) is the exception: the
    // server still updates it under that unchanged name.
    if (!isValidEnvVarName(key) && !existing.some(variable => variable.key === key)) {
      invalidNames++
      continue
    }
    if (!overwrite) {
      const missing = environmentsWithout(key, existing, targets)
      if (missing.length === 0) {
        counts.skipped++
        continue
      }
      const error = await callError(() => api.create(key, value, missing, mustStaySecret(key, existing)))
      if (error !== undefined) {
        onFailure(`Failed to create ${key}: ${getErrorMessage(error)}`)
        counts.failed++
      } else {
        counts.created++
      }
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
    const current = match.kind === 'same' ? match.variable : undefined
    const error = current
      ? await callError(() => api.update(current.id, key, value, environmentIds, current.include_in_preview))
      : await callError(() => api.create(key, value, environmentIds, mustStaySecret(key, existing)))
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
