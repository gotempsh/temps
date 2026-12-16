// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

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

export interface EnvImportApi {
  create: (key: string, value: string) => Promise<SdkOutcome>
  update: (id: number, key: string, value: string) => Promise<SdkOutcome>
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
 * Create or update each variable, counting a variable as written only when
 * the server accepted it. A variable that already exists is updated with
 * `overwrite` and skipped without it. Each refusal is reported through
 * `onFailure` with the server's reason.
 */
export async function applyEnvVariables(
  variables: Record<string, string>,
  existing: ReadonlyArray<{ id: number; key: string }>,
  overwrite: boolean,
  api: EnvImportApi,
  onFailure: (message: string) => void,
): Promise<EnvImportCounts> {
  const counts: EnvImportCounts = { created: 0, updated: 0, skipped: 0, failed: 0 }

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
    const current = existing.find(v => v.key === key)
    if (current && !overwrite) {
      counts.skipped++
      continue
    }
    const error = current
      ? await callError(() => api.update(current.id, key, value))
      : await callError(() => api.create(key, value))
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
