// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { ExecuteImportResponse, StepResult } from '@/api/client/types.gen'

export type ImportOutcome = 'running' | 'not-started' | 'failed'

/**
 * What an executed import ended as. Only `completed` means the application
 * was started and answered; anything this build does not know counts as
 * failed, so it is never shown as a success.
 */
export function importOutcome(
  status: ExecuteImportResponse['status']
): ImportOutcome {
  if (status === 'completed') return 'running'
  if (status === 'imported-not-started') return 'not-started'
  return 'failed'
}

/**
 * Servers that understand `start: false` put the notice on every plan. One
 * that does not would ignore the field and start the application anyway.
 */
export function canImportAsChosen(
  start: boolean,
  notice: string | null | undefined
): boolean {
  return start || Boolean(notice)
}

export const OUTCOME_TITLES: Record<ImportOutcome, string> = {
  running: 'Import completed',
  'not-started': 'Imported, not started',
  failed: 'Import failed',
}

export type StepOutcome = 'succeeded' | 'skipped' | 'failed'

/** A step that failed is failed even when it also says it was skipped. */
export function stepOutcome(
  step: Pick<StepResult, 'success' | 'skipped'>
): StepOutcome {
  if (!step.success) return 'failed'
  return step.skipped ? 'skipped' : 'succeeded'
}

export const STEP_LABELS: Record<StepOutcome, string> = {
  succeeded: 'Succeeded',
  skipped: 'Skipped',
  failed: 'Failed',
}
