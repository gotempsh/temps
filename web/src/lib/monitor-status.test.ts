// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  formatResponseTime,
  monitorStatusLabel,
  monitorStatusReason,
  returningNote,
} from './monitor-status'

test('an accepted non-2xx answer is healthy and says which', () => {
  const check = {
    current_status: 'operational',
    last_check_message: 'Returning HTTP 401',
    last_check_http_status: 401,
  }
  expect(returningNote(check)).toBe('returning HTTP 401')
  expect(monitorStatusReason(check)).toBeNull()
  expect(
    returningNote({
      current_status: 'operational',
      last_check_http_status: 204,
    })
  ).toBeNull()
})

test('every other status says why', () => {
  for (const [status, message] of [
    ['degraded', 'HTTP 404, expected 200'],
    ['major_outage', 'Connection failed'],
    ['unknown', 'Temps answered HTTP 403 itself'],
    ['operational', 'Behind sign-in: this address only lets people in'],
  ]) {
    const check = { current_status: status, last_check_message: message }
    expect(monitorStatusReason(check)).toBe(message)
    expect(returningNote(check)).toBeNull()
  }
  expect(monitorStatusReason({ current_status: 'operational' })).toBeNull()
})

test('a check that verified nothing is not called degraded', () => {
  const label = (current_status: string, last_check_message?: string) =>
    monitorStatusLabel({ current_status, last_check_message })
  expect(label('unknown', 'Temps answered HTTP 403 itself')).toBe('Unverified')
  expect(label('unknown')).toBe('Unknown')
  expect(label('partial_outage', 'HTTP 399')).toBe('Partial outage')
})

test('no response time is not 0 ms, and neither is a sub-millisecond one', () => {
  expect(formatResponseTime(null)).toBe('—')
  expect(formatResponseTime(undefined)).toBe('—')
  expect(formatResponseTime(0)).toBe('<1 ms')
  expect(formatResponseTime(0.6)).toBe('<1 ms')
  expect(formatResponseTime(12.4)).toBe('12 ms')
})
