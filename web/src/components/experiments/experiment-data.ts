// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** An experiment's facts, worded for the console. */

import { fmtDateTime } from '@temps-sdk/ds'
import type {
  ExperimentResponse,
  ExperimentStatus,
  VariantResult,
} from '@/api/client/types.gen'

export const EXPERIMENT_STATUSES: { value: ExperimentStatus; label: string }[] =
  [
    { value: 'draft', label: 'Draft' },
    { value: 'running', label: 'Running' },
    { value: 'stopping', label: 'Stopping' },
    { value: 'stopped', label: 'Stopped' },
    { value: 'completed', label: 'Completed' },
  ]

/** A result needs this many per variant before it calls a leader. */
export const MIN_EXPOSED = 100
export const MIN_CONVERTED = 10

function percent(rate: number): string {
  return `${Math.round(rate * 1000) / 10}%`
}

/** When it ends (running), or when it ended. */
export function endFact(experiment: ExperimentResponse): {
  label: string
  value: string
} {
  if (experiment.stopped_at)
    return {
      label: experiment.status === 'completed' ? 'Ended' : 'Stopped',
      value: fmtDateTime(experiment.stopped_at),
    }
  if (experiment.ends_at)
    return { label: 'Ends', value: fmtDateTime(experiment.ends_at) }
  return { label: 'Runs for', value: `${experiment.planned_days} days` }
}

/** The flag's exposure recording, and what it returns to. */
export function exposureFact(experiment: ExperimentResponse): string {
  const now = percent(experiment.exposure_sample_rate)
  const before = experiment.previous_exposure_sample_rate
  if (
    experiment.status === 'running' &&
    before !== null &&
    before !== undefined
  )
    return `${now}, back to ${percent(before)} when it ends`
  if (
    (experiment.status === 'stopped' || experiment.status === 'completed') &&
    before !== null &&
    before !== undefined
  )
    return `${now} while it ran, now ${percent(before)}`
  return now
}

/** Who or what ended it, from the recorded stop source. */
export function stopLine(experiment: ExperimentResponse): string | null {
  if (experiment.status !== 'stopped' && experiment.status !== 'completed')
    return null
  const at = experiment.stopped_at
    ? ` on ${fmtDateTime(experiment.stopped_at)}`
    : ''
  switch (experiment.stop_source) {
    case 'safety_check':
      return `Stopped automatically${at}: a variant breached a safety limit.`
    case 'planned_end':
      return `Ended as planned${at}.`
    case 'user':
      return `Stopped by hand${at}.`
    default:
      return `Stopped${at}.`
  }
}

/** How far a variant is from the minimum a result needs, or null when it has it. */
export function dataProgress(variant: VariantResult): string | null {
  if (variant.exposed >= MIN_EXPOSED && variant.converted >= MIN_CONVERTED)
    return null
  return `${Math.min(variant.exposed, MIN_EXPOSED)} of ${MIN_EXPOSED} exposed, ${Math.min(variant.converted, MIN_CONVERTED)} of ${MIN_CONVERTED} conversions`
}

/** Shared scale for every variant's interval: 0 to a little past the highest bound. */
export function intervalScale(variants: VariantResult[]): number {
  const top = Math.max(
    0,
    ...variants.map((v) => v.rate_upper ?? v.conversion_rate ?? 0)
  )
  if (top <= 0) return 1
  return Math.min(1, top * 1.15)
}

export function experimentHref(
  projectSlug: string,
  id: number | string
): string {
  return `/projects/${projectSlug}/analytics/experiments/${id}`
}

/**
 * How often the experiment page re-reads the experiment: a stop in progress
 * every 5 s, a running one every minute (the safety check, its planned end
 * or another user can end it), anything else never.
 */
export function experimentRefetchMs(
  status: ExperimentResponse['status'] | undefined
): number | false {
  if (status === 'stopping') return 5_000
  if (status === 'running') return 60_000
  return false
}

/** A stopped or completed experiment can run again, as a new draft. */
export function canRunAgain(experiment: ExperimentResponse): boolean {
  return experiment.status === 'stopped' || experiment.status === 'completed'
}

/** The toast after a copy: what happened, then what did not carry over. */
export function runAgainToast(
  from: string,
  needsFixing: readonly string[]
): { message: string; description?: string } {
  const message = `Draft copied from ${from}; review and start it`
  return needsFixing.length === 0
    ? { message }
    : { message, description: `To fix: ${needsFixing.join('; ')}` }
}

/** The secondary goals by name (an id when the goal is gone), or null. */
export function secondaryGoalsFact(
  ids: readonly number[],
  goals: readonly { id: number; name: string }[] | undefined
): string | null {
  if (ids.length === 0) return null
  return ids
    .map((id) => goals?.find((goal) => goal.id === id)?.name ?? `Goal ${id}`)
    .join(', ')
}

const SECTION_LABELS: Record<string, string> = {
  ai_cost: 'AI cost',
  p95_latency: 'Latency (p95)',
  primary_metric: 'Primary metric',
}

/** A results section the server could not compute, by its name. */
export function unavailableSectionLabel(section: string): string {
  const known = SECTION_LABELS[section]
  if (known) return known
  const words = section.replace(/_/g, ' ')
  return words.charAt(0).toUpperCase() + words.slice(1)
}

/** A reason without the API path agents follow, which the console has no use for. */
export function consoleReason(reason: string): string {
  return reason.replace(/\s*\(API: [^)]*\)/g, '')
}
