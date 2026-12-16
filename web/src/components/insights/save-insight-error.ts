// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** Where a refused save of a saved insight is shown. */
export type SaveInsightError =
  { field: 'name'; message: string } | { field: 'form'; message: string }

/** A 409 names the conflict: a taken name, or the project's limit of 500. */
export function saveInsightError(error: unknown): SaveInsightError {
  const problem = (error ?? {}) as { status?: number; detail?: string | null }
  const detail = problem.detail ?? ''
  if (problem.status === 409 && detail.includes('already exists'))
    return { field: 'name', message: 'That name is taken' }
  if (problem.status === 409 && detail.includes('most allowed'))
    return {
      field: 'form',
      message:
        'This project keeps at most 500 saved insights. Delete one first.',
    }
  return { field: 'form', message: detail || 'The insight could not be saved.' }
}
