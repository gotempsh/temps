// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * The parameters a service edit sends: only what the user changed.
 *
 * Sending every field back on save made the edit depend on fields the user
 * never touched. A PostgreSQL cluster refuses any `env` value (its members
 * are created by the cluster reconciler, which does not apply overrides), so
 * an edit form that echoed `env` back made every cluster edit fail.
 */

import {
  ENV_OVERRIDES_PARAMETER,
  buildEnvPatch,
  parseEnvText,
  type EnvOverrides,
} from './env-overrides'

/**
 * A stored or default parameter value as the text an input shows. Objects
 * and arrays are JSON (`{"TZ":"Europe/Madrid"}`), never `[object Object]`;
 * a missing value is the empty string.
 */
export function formatParameterValue(value: unknown): string {
  if (value === undefined || value === null) return ''
  if (typeof value === 'object') return JSON.stringify(value)
  return String(value)
}

/**
 * The parameter inputs after the service was refetched: each field the
 * user has not edited shows its newly `loaded` value, and each one they
 * have edited keeps what they typed. A change saved elsewhere (another
 * session, the API) must not erase an edit in progress on another field.
 */
export function refreshParameterInputs(
  loaded: Record<string, string>,
  current: Record<string, string | undefined>,
  isEdited: (name: string) => boolean
): Record<string, string> {
  const next: Record<string, string> = {}
  for (const [name, value] of Object.entries(loaded)) {
    const typed = current[name]
    next[name] = isEdited(name) && typed !== undefined ? typed : value
  }
  return next
}

/** Why a service's environment overrides cannot be edited, if they cannot. */
export function envOverridesUnavailableReason(service: {
  topology?: string | null
  backend?: unknown
}): string | undefined {
  if (service.topology === 'cluster') {
    return "Environment overrides aren't available for PostgreSQL clusters yet: their members are created by the cluster reconciler, which does not apply them."
  }
  if (service.backend === 'minio') {
    return 'Environment overrides are not available for MinIO services; RustFS and Garage support them.'
  }
  return undefined
}

export interface EditableParameter {
  name: string
  type?: string
}

export interface UpdateParametersInput {
  /** The generic fields the form renders. */
  parameters: EditableParameter[]
  /** What the user submitted, as the inputs hold it. */
  values: Record<string, string | undefined>
  /** What each input was loaded with. */
  loaded: Record<string, string | undefined>
  /** The env editor, when the service accepts overrides at all. */
  env?: {
    /** The editor's text on submit. */
    text: string
    /** The overrides the editor was loaded with. */
    baseline: EnvOverrides
  }
}

/**
 * The `parameters` object of the update request. A field is sent only when
 * its value differs from what it was loaded with; a blank field (a secret
 * left blank keeps the stored one) is never sent. `env` is sent only as the
 * per-variable patch of what the user edited, and never when `env` is
 * absent (a service that does not accept overrides, such as a cluster).
 */
export function buildUpdateParameters({
  parameters,
  values,
  loaded,
  env,
}: UpdateParametersInput): Record<string, string | number | object> {
  const out: Record<string, string | number | object> = {}
  for (const param of parameters) {
    // `env` has its own editor; never send it from a generic field.
    if (param.name === ENV_OVERRIDES_PARAMETER) continue
    const value = values[param.name]
    if (value === undefined || value === null || value === '') continue
    if (value === (loaded[param.name] ?? '')) continue
    out[param.name] = param.type === 'number' ? Number(value) : value
  }
  if (env) {
    const parsed = parseEnvText(env.text)
    if (parsed.ok) {
      const patch = buildEnvPatch(env.baseline, parsed.overrides)
      if (patch !== undefined) out[ENV_OVERRIDES_PARAMETER] = patch
    }
  }
  return out
}

/**
 * The titles of the 409 the server answers when an edit was saved but could
 * not be applied to the running container (an edited host port, or
 * environment overrides, whose replacement was refused or rolled back).
 */
const SAVED_BUT_NOT_APPLIED_TITLES = new Set([
  'Host Port Not Applied',
  'Environment Overrides Not Applied',
  'Port Change Rolled Back',
])

/**
 * The title of the 409 the server answers when applying an edit failed and
 * the edited host ports were stored as they were before: the rest of the
 * edit is saved, the parameters in `restored_parameters` are not.
 */
export const PORT_CHANGE_ROLLED_BACK_TITLE = 'Port Change Rolled Back'

/**
 * The parameters a failed save stored again as they were (`{ port: "5432",
 * docker_image: "mariadb:11.4" }`), or `null` when the failure was not a
 * rolled-back port change. The form keeps those fields as unsaved edits, so
 * a retry sends them again. `restored_parameters` names an image edited with
 * the ports too; a server that sends only `restored_ports` is read as before.
 */
export function rolledBackParameters(
  error: unknown
): Record<string, string> | null {
  if (!error || typeof error !== 'object') return null
  const problem = error as {
    status?: unknown
    title?: unknown
    restored_parameters?: unknown
    restored_ports?: unknown
  }
  if (
    problem.status !== 409 ||
    problem.title !== PORT_CHANGE_ROLLED_BACK_TITLE
  ) {
    return null
  }
  const named =
    problem.restored_parameters &&
    typeof problem.restored_parameters === 'object'
      ? problem.restored_parameters
      : problem.restored_ports
  if (!named || typeof named !== 'object') return null
  const restored: Record<string, string> = {}
  for (const [name, value] of Object.entries(named)) {
    if (typeof value === 'string' || typeof value === 'number') {
      restored[name] = String(value)
    }
  }
  return restored
}

/**
 * Whether a failed save still stored the edit: the server answers 409 with
 * one of the titles above. The form must then treat what it sent as the
 * stored value, or setting a field back to its previous value would send
 * nothing and the server would retry the edit the user just reverted.
 */
export function isSavedButNotApplied(error: unknown): boolean {
  if (!error || typeof error !== 'object') return false
  const problem = error as { status?: unknown; title?: unknown }
  return (
    problem.status === 409 &&
    typeof problem.title === 'string' &&
    SAVED_BUT_NOT_APPLIED_TITLES.has(problem.title)
  )
}
