// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ProblemDetails } from '@/api/client'

export type SensitiveActionProblem = ProblemDetails & {
  // Compatibility with clients that represented extension members as a nested map.
  extensions?: Record<string, unknown>
  error_code?: string
  mfa_setup_required?: boolean
}

function extension<T>(
  problem: SensitiveActionProblem,
  key: string
): T | undefined {
  const direct = problem[key as keyof SensitiveActionProblem]
  if (direct !== undefined) return direct as T
  return problem.extensions?.[key] as T | undefined
}

export function isStepUpRequired(
  error: unknown
): error is SensitiveActionProblem {
  if (!error || typeof error !== 'object') return false
  const problem = error as SensitiveActionProblem
  return extension<string>(problem, 'error_code') === 'STEP_UP_REQUIRED'
}

export function requiresMfaSetup(problem: SensitiveActionProblem): boolean {
  return extension<boolean>(problem, 'mfa_setup_required') === true
}

/** Wrap a destructive retry so duplicate verification callbacks cannot run it twice. */
export function oneShotSensitiveActionRetry(retry: () => void): () => void {
  let consumed = false
  return () => {
    if (consumed) return
    consumed = true
    retry()
  }
}

/** Per-call callbacks a save passes to its mutation. */
export interface SaveCallbacks {
  onSuccess: () => void
  onError: (error: unknown) => void
}

/**
 * A save whose retry after identity verification carries the same `onSaved`
 * as the first attempt. Retrying with the bare variables would drop the
 * per-call callback, so whatever the caller does once the server stored the
 * body (moving an editor's baseline) would never run. `onFailure` gets both
 * too, for a refusal the person can accept and send again.
 */
export function saveWithVerificationRetry<V>(
  mutate: (variables: V, callbacks: SaveCallbacks) => void,
  handleSensitiveActionError: (error: unknown, retry: () => void) => boolean,
  onFailure: (error: unknown, variables: V, onSaved: () => void) => void
): (variables: V, onSaved: () => void) => void {
  const save = (variables: V, onSaved: () => void): void => {
    mutate(variables, {
      onSuccess: onSaved,
      onError: (error) => {
        if (handleSensitiveActionError(error, () => save(variables, onSaved)))
          return
        onFailure(error, variables, onSaved)
      },
    })
  }
  return save
}

export function canCloseSensitiveActionDialog(isVerifying: boolean): boolean {
  return !isVerifying
}

export function sensitiveActionErrorMessage(
  error: unknown,
  fallback: string
): string {
  if (!error || typeof error !== 'object') return fallback
  const problem = error as { detail?: unknown; message?: unknown }
  if (typeof problem.detail === 'string' && problem.detail.trim()) {
    return problem.detail
  }
  if (typeof problem.message === 'string' && problem.message.trim()) {
    return problem.message
  }
  return fallback
}
