// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import type { PersonDeletionResponse } from '@/api/client/types.gen'
import { deletionCounts, deletionInFlight, deletionSubject } from './deletion'
import { DeletionRecord } from './PersonDeletions'

function record(
  over: Partial<PersonDeletionResponse> = {}
): PersonDeletionResponse {
  return {
    id: 17,
    project_id: 4,
    subject_kind: 'user_id',
    status: 'completed',
    attempts: 1,
    created_at: '2026-12-01T10:00:00Z',
    started_at: '2026-12-01T10:00:01Z',
    completed_at: '2026-12-01T10:00:09Z',
    visitors_requested: 5,
    visitors_deleted: 3,
    events_deleted: 120,
    replays_deleted: 2,
    error_events_deleted: 1,
    error_groups_redacted: 1,
    notifications_deleted: 1,
    alarms_deleted: 1,
    emails_kept: 0,
    customer_refs_kept: 0,
    request_logs_deleted: 9,
    sessions_deleted: 4,
    performance_metrics_deleted: 6,
    emails_deleted: 1,
    emails_redacted: 0,
    revenue_events_anonymized: 2,
    ai_usage_untagged: 3,
    replica_visitors_pending: 0,
    ...over,
  }
}

test('each status has its verdict and only unfinished work polls', () => {
  const cases = [
    ['pending', 'Queued', true],
    ['running', 'Deleting', true],
    ['completed', 'Completed', false],
    ['failed', 'Failed', false],
  ] as const
  for (const [status, label, polls] of cases) {
    const html = renderToStaticMarkup(
      <DeletionRecord record={record({ status })} />
    )
    expect(html).toContain(label)
    expect(deletionInFlight(record({ status }))).toBe(polls)
  }
})

test('the record counts what it removed and never shows the user id', () => {
  const counts = deletionCounts(record())
  expect(counts[0]).toEqual({ label: 'Visitors', value: '3 of 5' })
  expect(counts.find((c) => c.label === 'Error alerts')?.value).toBe('2')
  expect(deletionSubject(record())).toBe('User ID')
  expect(deletionSubject(record({ subject_kind: 'visitor' }))).toBe(
    'Anonymous visitor'
  )
})

test('replica copies still pending are called out', () => {
  const html = renderToStaticMarkup(
    <DeletionRecord
      record={record({ status: 'running', replica_visitors_pending: 2 })}
    />
  )
  expect(html).toContain(
    'ClickHouse copies of 2 visitors are still being removed.'
  )
})

test('a failing step says when it retries, a failed one how often it tried', () => {
  const retrying = renderToStaticMarkup(
    <DeletionRecord
      record={record({
        status: 'running',
        last_error: 'request logs: connection reset',
        retry_after: '2026-12-01T14:32:00Z',
      })}
    />
  )
  expect(retrying).toContain('request logs: connection reset')
  expect(retrying).toContain('Retries at')
  const failed = renderToStaticMarkup(
    <DeletionRecord
      record={record({ status: 'failed', attempts: 5, last_error: 'gave up' })}
    />
  )
  expect(failed).toContain('Failed after 5 attempts.')
})

test('a final sweep still to run shows when it runs', () => {
  const html = renderToStaticMarkup(
    <DeletionRecord
      record={record({ replica_sweep_after: '2026-12-01T11:05:09Z' })}
    />
  )
  expect(html).toContain('Final sweep')
  expect(
    renderToStaticMarkup(<DeletionRecord record={record()} />)
  ).not.toContain('Final sweep')
})
