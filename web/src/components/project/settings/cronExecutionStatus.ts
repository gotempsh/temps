// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CronExecutionInfo } from '@/api/client'
import type { StatusTone } from '@temps-sdk/ds'

/** How an execution ended, by the run state the API reports for every kind
 * of cron (an `http` call is `running` until it is answered). */
export function executionStatus(execution: CronExecutionInfo): {
  tone: StatusTone
  label: string
} {
  switch (execution.state) {
    case 'running':
      return { tone: 'running', label: 'Running' }
    case 'succeeded':
      return { tone: 'ok', label: 'Success' }
    case 'skipped':
      return { tone: 'idle', label: 'Skipped' }
    case 'failed':
      return { tone: 'error', label: 'Failed' }
  }
}

/** Whether the run has an answer to report: a call still waiting for one, or
 * an occurrence that was skipped, has neither a status code nor a duration. */
export function executionAnswered(execution: CronExecutionInfo): boolean {
  return execution.state !== 'running' && execution.state !== 'skipped'
}
