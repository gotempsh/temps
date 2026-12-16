// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/** The insight API's verdicts in the console's status vocabulary. */

import type { StatusTone } from '@temps-sdk/ds'
import type {
  BaselineVerdict,
  ExperimentStatus,
  ImpactVerdict,
  MetricDirection,
  PersonDeletionStatus,
} from '@/api/client/types.gen'

export interface VerdictMeta {
  tone: StatusTone
  label: string
}

export function impactVerdict(verdict: ImpactVerdict): VerdictMeta {
  switch (verdict) {
    case 'improved':
      return { tone: 'ok', label: 'Improved' }
    case 'regressed':
      return { tone: 'error', label: 'Regressed' }
    case 'no_significant_change':
      return { tone: 'idle', label: 'No clear change' }
    case 'not_enough_data':
      return { tone: 'idle', label: 'Not enough data' }
  }
}

export function baselineVerdict(verdict: BaselineVerdict): VerdictMeta {
  switch (verdict) {
    case 'below_normal':
      return { tone: 'error', label: 'Below normal' }
    case 'within_normal':
      return { tone: 'ok', label: 'Within normal' }
    case 'above_normal':
      return { tone: 'ok', label: 'Above normal' }
    case 'not_enough_data':
      return { tone: 'idle', label: 'Not enough data' }
  }
}

export function directionVerdict(direction: MetricDirection): VerdictMeta {
  switch (direction) {
    case 'worse':
      return { tone: 'error', label: 'Worse' }
    case 'better':
      return { tone: 'ok', label: 'Better' }
    case 'unchanged':
      return { tone: 'idle', label: 'No clear change' }
    case 'unknown':
      return { tone: 'idle', label: 'Unknown' }
  }
}

/** Page speed against conversion; the API sends it as a string. */
export function pageSpeedVerdict(verdict: string): VerdictMeta {
  switch (verdict) {
    case 'slower_converts_less':
      return { tone: 'error', label: 'Slow loads convert less' }
    case 'no_significant_difference':
      return { tone: 'idle', label: 'No clear difference' }
    case 'slower_converts_more':
      return { tone: 'idle', label: 'Slow loads convert more' }
    default:
      return { tone: 'idle', label: 'Needs 30 visitors per side' }
  }
}

export function experimentStatus(status: ExperimentStatus): VerdictMeta {
  switch (status) {
    case 'draft':
      return { tone: 'idle', label: 'Draft' }
    case 'running':
      return { tone: 'running', label: 'Running' }
    case 'stopping':
      return { tone: 'running', label: 'Stopping' }
    case 'stopped':
      return { tone: 'warn', label: 'Stopped' }
    case 'completed':
      return { tone: 'ok', label: 'Completed' }
  }
}

export function deletionStatus(status: PersonDeletionStatus): VerdictMeta {
  switch (status) {
    case 'pending':
      return { tone: 'idle', label: 'Queued' }
    case 'running':
      return { tone: 'running', label: 'Deleting' }
    case 'completed':
      return { tone: 'ok', label: 'Completed' }
    case 'failed':
      return { tone: 'error', label: 'Failed' }
  }
}
