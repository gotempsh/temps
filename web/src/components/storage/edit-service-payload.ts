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

/**
 * The settings no container is created with. Temps does not replace the
 * container of a service on a worker node, so these are all that can change
 * there; the server refuses the others.
 */
const STORED_ONLY_PARAMETERS = ['buckets', 'ssl_mode']

/** Why a service's container settings cannot be edited, if they cannot. */
export function containerSettingsUnavailableReason(service: {
  nodeId?: number | null
}): string | undefined {
  if (service.nodeId == null) return undefined
  return "This service runs on a worker node, where Temps doesn't replace a service's container. Its image, ports, environment and other container settings can't be changed. To use other values, take a backup, create a service with them on the node and restore into it."
}

/** Whether an edit of the service can change `parameter`. */
export function isParameterEditable(
  parameter: string,
  service: { nodeId?: number | null }
): boolean {
  return service.nodeId == null || STORED_ONLY_PARAMETERS.includes(parameter)
}

/** Why a service's environment overrides cannot be edited, if they cannot. */
export function envOverridesUnavailableReason(service: {
  topology?: string | null
  backend?: unknown
  nodeId?: number | null
}): string | undefined {
  if (service.nodeId != null) {
    return "Environment overrides can't be changed for a service on a worker node."
  }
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
