// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * How many queued analytics points a refused fidelity downgrade would
 * discard, when the server refused it only for want of the operator's
 * confirmation (`blocked_by: "queued_metrics_discard"`). `null` for any other
 * error, which is shown as it is.
 */
export function queuedMetricsToConfirm(error: unknown): number | null {
  if (!error || typeof error !== 'object') return null
  const problem = error as { blocked_by?: unknown; queued_metrics?: unknown }
  return problem.blocked_by === 'queued_metrics_discard' &&
    typeof problem.queued_metrics === 'number'
    ? problem.queued_metrics
    : null
}

/** What confirming the discard of `count` queued analytics points means. */
export function discardQueuedMetricsDescription(count: number): string {
  const points = count === 1 ? '1 analytics point' : `${count} analytics points`
  return `${points} queued for Temps Cloud cannot be delivered while telemetry export is off or this instance is unlinked. Lowering the fidelity discards them: they will never be delivered.`
}
