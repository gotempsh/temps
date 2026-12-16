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

  for (const [key, value] of Object.entries(variables)) {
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

  return counts
}
