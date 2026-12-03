// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  acceptableCode,
  acceptedStatusesProblem,
  accepts,
  acceptsServerErrors,
  patternsOf,
  presetOf,
  splitAcceptedStatuses,
} from './accepted-statuses'

test('a stored list names its preset, whatever its order', () => {
  expect(presetOf([])).toBe('default')
  expect(presetOf(['3xx', '2xx'])).toBe('success')
  expect(presetOf(['200'])).toBe('only200')
  expect(presetOf(['200', '401'])).toBe('custom')
  expect(presetOf(['2xx'])).toBe('custom')
})

test('each preset saves what it says, and custom what was typed', () => {
  expect(patternsOf('default', '401')).toEqual([])
  expect(patternsOf('success', '401')).toEqual(['2xx', '3xx'])
  expect(patternsOf('only200', '401')).toEqual(['200'])
  expect(patternsOf('custom', ' 200-299, 2XX\n401 ,')).toEqual([
    '200-299',
    '2xx',
    '401',
  ])
})

test('a custom list is checked before it is sent', () => {
  for (const valid of ['200', '2xx', '200-299', '200 - 299', '100, 599, 5xx'])
    expect(acceptedStatusesProblem(splitAcceptedStatuses(valid))).toBeNull()
  for (const invalid of ['', 'ok', '99', '600', '6xx', '299-200', '20', '2x'])
    expect(
      acceptedStatusesProblem(splitAcceptedStatuses(invalid))
    ).not.toBeNull()
  const eleven = Array.from({ length: 11 }, (_, i) => String(200 + i))
  expect(acceptedStatusesProblem(eleven)).toContain('at most 10')
  expect(acceptedStatusesProblem(['200', 'teapot'])).toContain('teapot')
})

test('the default accepts every response below 500', () => {
  for (const code of [200, 204, 301, 401, 404, 429])
    expect(accepts([], code)).toBe(true)
  for (const code of [500, 503]) expect(accepts([], code)).toBe(false)
  expect(accepts(['200-299', '401'], 401)).toBe(true)
  expect(accepts(['200-299', '401'], 404)).toBe(false)
})

test('a list that counts a server error as healthy is recognised', () => {
  for (const list of [['503'], ['5xx'], ['200-599'], ['2xx', '500']])
    expect(acceptsServerErrors(list)).toBe(true)
  for (const list of [[], ['2xx', '3xx'], ['200-499']])
    expect(acceptsServerErrors(list)).toBe(false)
})

test('only a code the application answered, and is not accepted, can be accepted', () => {
  expect(acceptableCode(['200'], 'degraded', 404)).toBe(404)
  // Temps answered, or nothing did.
  expect(acceptableCode(['200'], 'unknown', null)).toBeNull()
  expect(acceptableCode(['200'], 'degraded', null)).toBeNull()
  // A server error is accepted only on purpose.
  expect(acceptableCode(['200'], 'major_outage', 503)).toBeNull()
  // Already saved; the next check will say so.
  expect(acceptableCode(['200', '404'], 'degraded', 404)).toBeNull()
  // The default list would be replaced by this one code.
  expect(acceptableCode([], 'degraded', 404)).toBeNull()
  expect(acceptableCode(['200'], 'operational', 200)).toBeNull()
})
