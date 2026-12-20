// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import type { VaultAccessEventResponse } from '@/api/client'
import {
  describeAction,
  describeRequest,
  outcomeLabel,
  outcomeTone,
  parseOutcome,
  parseRange,
  rangeSince,
} from './vault-access-log'

function event(
  overrides: Partial<VaultAccessEventResponse> = {}
): VaultAccessEventResponse {
  return {
    event_id: 'evt-1',
    at: '2026-12-17T10:00:00Z',
    action: 'proxy.inject',
    outcome: 'success',
    method: 'POST',
    host: 'api.example.com:443',
    path: '/v1/messages',
    detail: {},
    ...overrides,
  }
}

test('requests read as method, host and path, without the default port', () => {
  expect(describeRequest(event())).toBe('POST api.example.com/v1/messages')
  expect(
    describeRequest(
      event({ host: 'git.example.com:8443', path: null, method: null })
    )
  ).toBe('git.example.com:8443')
  expect(describeRequest(event({ host: null, path: null, method: null }))).toBe(
    '—'
  )
})

test('a gap row says how many events were not recorded', () => {
  expect(
    describeRequest(
      event({ action: 'access_log.dropped', detail: { dropped_events: '128' } })
    )
  ).toBe('128 events could not be recorded')
  expect(describeAction('access_log.dropped')).toBe('Events not recorded')
})

test('actions get plain words and unknown ones stay visible', () => {
  expect(describeAction('proxy.deny')).toBe('Request refused')
  expect(describeAction('proxy.rate_limited')).toBe('Rate limited')
  expect(describeAction('proxy.something_new')).toBe('proxy.something_new')
})

test('refusals warn, failures and rejected credentials stand out', () => {
  expect(outcomeTone(event())).toBe('ok')
  expect(outcomeTone(event({ outcome: 'denied' }))).toBe('warn')
  expect(outcomeTone(event({ outcome: 'failure' }))).toBe('error')
  const rejected = event({ action: 'proxy.response', status: 401 })
  expect(outcomeTone(rejected)).toBe('warn')
  expect(outcomeLabel(rejected)).toBe('401')
  expect(outcomeLabel(event({ outcome: 'denied' }))).toBe('Refused')
})

test('filters from the URL fall back to safe defaults', () => {
  expect(parseOutcome('denied')).toBe('denied')
  expect(parseOutcome('drop table')).toBe('all')
  expect(parseOutcome(null)).toBe('all')
  expect(parseRange('7d')).toBe('7d')
  expect(parseRange('forever')).toBe('24h')
})

test('a range starts on a whole minute so the query stays cached', () => {
  const now = Date.parse('2026-12-17T10:30:42.123Z')
  expect(rangeSince('1h', now)).toBe('2026-12-17T09:30:00.000Z')
  expect(rangeSince('24h', now)).toBe('2026-12-16T10:30:00.000Z')
  expect(rangeSince('1h', now + 1000)).toBe(rangeSince('1h', now))
})
