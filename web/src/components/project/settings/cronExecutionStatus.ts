// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { CronExecutionInfo } from '@/api/client'
import type { StatusTone } from '@temps-sdk/ds'

/** How an execution ended, by the run state the API reports for every kind
 * of cron (an `http` call is `running` until it is answered). A server from
 * before `state` was always reported sends none for an answered `http` call:
 * that one is read by its status code. */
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
    default: {
      const succeeded =
        execution.status_code >= 200 && execution.status_code < 300
      return succeeded
        ? { tone: 'ok', label: 'Success' }
        : { tone: 'error', label: 'Failed' }
    }
  }
}

/** Whether the run has an answer to report: a call still waiting for one, or
 * an occurrence that was skipped, has neither a status code nor a duration. */
export function executionAnswered(execution: CronExecutionInfo): boolean {
  return execution.state !== 'running' && execution.state !== 'skipped'
}

/** How often the history is read again while a run in it is still going. */
export const RUNNING_EXECUTIONS_POLL_MS = 5_000

/** The history's refetch interval: poll while any listed run is still
 * running, so a slow call's row reaches its final status and duration
 * without a reload; stop once none is. */
export function executionsPollInterval(
  executions: CronExecutionInfo[] | undefined
): number | false {
  return executions?.some((execution) => execution.state === 'running')
    ? RUNNING_EXECUTIONS_POLL_MS
    : false
}
