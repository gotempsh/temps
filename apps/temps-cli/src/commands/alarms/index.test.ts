// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { test, expect, describe } from 'bun:test'
import {
  backlogCleanupCommand,
  buildAgeWindow,
  buildBulkFilter,
  buildBulkRequest,
  MAX_BULK_ALARM_IDS,
  notificationProblem,
  parseAlarmAge,
  parseAlarmIds,
} from './index.js'
import { SILENCE_DURATION_HELP } from './endpoints.js'

describe('parseAlarmIds', () => {
  test('parses and de-duplicates positive integer IDs', () => {
    expect(parseAlarmIds(['12', '13', '12'])).toEqual([12, 13])
  })

  test('rejects anything that is not a positive integer', () => {
    for (const bad of ['abc', '0', '-3', '1.5', '']) {
      expect(() => parseAlarmIds([bad])).toThrow('Invalid alarm ID')
    }
  })
})

describe('buildBulkFilter', () => {
  test('maps CLI flags onto the API filter fields', () => {
    expect(
      buildBulkFilter({
        status: 'firing',
        severity: 'critical',
        type: 'container_crash',
        environmentId: '4',
        deploymentId: '9',
      }),
    ).toEqual({
      status: 'firing',
      severity: 'critical',
      alarm_type: 'container_crash',
      environment_id: 4,
      deployment_id: 9,
    })
  })

  test('an empty filter matches every active alarm', () => {
    expect(buildBulkFilter({})).toEqual({})
  })

  test('rejects a non-numeric environment ID', () => {
    expect(() => buildBulkFilter({ environmentId: 'prod' })).toThrow('--environment-id')
  })
})

describe('buildBulkRequest', () => {
  test('explicit IDs become alarm_ids', () => {
    expect(buildBulkRequest('resolve', ['3', '4'], {})).toEqual({
      action: 'resolve',
      alarm_ids: [3, 4],
    })
  })

  test('--all becomes a filter request', () => {
    expect(buildBulkRequest('acknowledge', [], { all: true, type: 'high_cpu' })).toEqual({
      action: 'acknowledge',
      filter: { alarm_type: 'high_cpu' },
    })
  })

  test('requires either IDs or --all', () => {
    expect(() => buildBulkRequest('resolve', [], {})).toThrow('--all')
  })

  test('rejects IDs combined with --all', () => {
    expect(() => buildBulkRequest('resolve', ['1'], { all: true })).toThrow('not both')
  })

  test('rejects filters without --all, so they are never silently ignored', () => {
    expect(() => buildBulkRequest('resolve', ['1'], { type: 'container_crash' })).toThrow('only apply with --all')
  })

  test('rejects more IDs than one request may carry', () => {
    const ids = Array.from({ length: MAX_BULK_ALARM_IDS + 1 }, (_, i) => String(i + 1))
    expect(() => buildBulkRequest('resolve', ids, {})).toThrow(`At most ${MAX_BULK_ALARM_IDS}`)
  })
})

describe('age windows', () => {
  test('accepts minutes, hours, days and weeks', () => {
    expect(parseAlarmAge('30m', '--since')).toBe('30m')
    expect(parseAlarmAge(' 7d ', '--since')).toBe('7d')
    expect(parseAlarmAge('2w', '--older-than')).toBe('2w')
    expect(parseAlarmAge(undefined, '--since')).toBeUndefined()
  })

  test('rejects anything else, naming the flag', () => {
    for (const bad of ['', '7', '0d', '-1h', '1.5h', '7y', 'yesterday']) {
      expect(() => parseAlarmAge(bad, '--older-than')).toThrow('--older-than')
    }
  })

  test('maps onto the API query fields and rejects an empty window', () => {
    expect(buildAgeWindow({ since: '30d', olderThan: '7d' })).toEqual({ since: '30d', older_than: '7d' })
    expect(buildAgeWindow({})).toEqual({})
    expect(() => buildAgeWindow({ since: '1d', olderThan: '7d' })).toThrow('must be longer')
    expect(() => buildAgeWindow({ since: '24h', olderThan: '1d' })).toThrow('must be longer')
  })

  test('--all --older-than becomes a stale-backlog bulk filter', () => {
    expect(buildBulkRequest('resolve', [], { all: true, olderThan: '7d', type: 'container_restart' })).toEqual({
      action: 'resolve',
      filter: { alarm_type: 'container_restart', older_than: '7d' },
    })
    expect(buildBulkFilter({ since: '24h' })).toEqual({ since: '24h' })
  })

  test('age flags are filters too, so they need --all', () => {
    expect(() => buildBulkRequest('resolve', ['1'], { olderThan: '7d' })).toThrow('only apply with --all')
  })
})

describe('silence help', () => {
  test('says the silence covers future alarms of the scope, not only this one', () => {
    expect(SILENCE_DURATION_HELP).toContain('new alarms of this scope')
    expect(SILENCE_DURATION_HELP).toContain('not only this alarm')
  })
})

describe('backlogCleanupCommand', () => {
  test('is a runnable command naming the summarized project, not the linked directory', () => {
    expect(backlogCleanupCommand({ kind: 'project', projectId: 7 })).toBe(
      'temps alarms resolve --all --older-than 7d --project-id 7',
    )
  })

  test('keeps --system for a system summary', () => {
    expect(backlogCleanupCommand({ kind: 'system' })).toBe('temps alarms resolve --all --older-than 7d --system')
  })

  test('stays inside the summary --since window', () => {
    const command = backlogCleanupCommand({ kind: 'project', projectId: 7 }, '30d')
    expect(command).toBe('temps alarms resolve --all --older-than 7d --since 30d --project-id 7')
    // The suggested filter is one the API accepts.
    expect(buildAgeWindow({ since: '30d', olderThan: '7d' })).toEqual({ since: '30d', older_than: '7d' })
  })

  test('suggests nothing when the window cannot hold a week-old alarm', () => {
    expect(backlogCleanupCommand({ kind: 'system' }, '7d')).toBeUndefined()
    expect(backlogCleanupCommand({ kind: 'system' }, '24h')).toBeUndefined()
    expect(backlogCleanupCommand({ kind: 'system' }, '1w')).toBeUndefined()
    expect(backlogCleanupCommand({ kind: 'system' }, '8d')).toBe('temps alarms resolve --all --older-than 7d --since 8d --system')
  })
})

describe('notificationProblem', () => {
  const notification = { kind: 'fired', status: 'failed', attempts: 10, reason: 'slack: HTTP 500' }

  test('says that and why nobody was told', () => {
    expect(notificationProblem({ id: 7, notification })).toBe(
      'Alarm 7: its notification was not delivered: slack: HTTP 500',
    )
    expect(notificationProblem({ id: 7, notification: { ...notification, kind: 'resolved' } })).toContain(
      'its recovery notification was not delivered',
    )
    expect(notificationProblem({ id: 7, notification: { ...notification, status: 'no_destination' } })).toContain(
      'no destination for its notification',
    )
  })

  test('a pending one is a problem only after a failed attempt', () => {
    const pending = { ...notification, status: 'pending', next_attempt_at: '2027-01-02T10:00:00Z' }
    expect(notificationProblem({ id: 7, notification: { ...pending, attempts: 0 } })).toBeUndefined()
    expect(notificationProblem({ id: 7, notification: { ...pending, attempts: 1 } })).toContain(
      'is not delivered yet, next attempt',
    )
  })

  test('says nothing when it was delivered, held back or never owed', () => {
    expect(notificationProblem({ id: 7 })).toBeUndefined()
    expect(notificationProblem({ id: 7, notification: null })).toBeUndefined()
    for (const status of ['delivered', 'throttled']) {
      expect(notificationProblem({ id: 7, notification: { ...notification, status } })).toBeUndefined()
    }
  })
})
