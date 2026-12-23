// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { filterParams, parseFilters, toQuery, writeFilters } from './codec'
import { exampleFilters as schema } from './test-schema'
import type { FilterValues } from './types'

type Values = FilterValues<typeof schema.fields>

function roundTrip(values: Values) {
  const written = writeFilters(schema, new URLSearchParams(), values)
  return { written, parsed: parseFilters(schema, written) }
}

describe('URL round trip, one case per kind', () => {
  const cases: [string, Values, string][] = [
    ['enum', { method: 'POST' }, 'method=POST'],
    [
      'enum with several values',
      { country: ['Spain', 'France'] },
      'filter_country=Spain&filter_country=France',
    ],
    [
      'text, first operator',
      { path: { op: 'contains', value: '/api' } },
      'path=%2Fapi',
    ],
    [
      'text, second operator to its own param',
      { path: { op: 'is', value: '/api/orders' } },
      'path_exact=%2Fapi%2Forders',
    ],
    ['number', { status_code: 500 }, 'status_code=500'],
    [
      'range, only min',
      { response_time: { min: 500 } },
      'response_time_min=500',
    ],
    [
      'range, only max',
      { response_time: { max: 2000 } },
      'response_time_max=2000',
    ],
    [
      'range, both',
      { response_time: { min: 500, max: 2000 } },
      'response_time_min=500&response_time_max=2000',
    ],
    ['boolean true', { is_bot: true }, 'is_bot=true'],
    ['boolean false', { is_bot: false }, 'is_bot=false'],
    ['flag', { exclude_synthetic: true }, 'exclude_synthetic=true'],
    ['flag with its own on-value', { activity: true }, 'activity=all'],
    ['integer id', { service: '12' }, 'project_id=12'],
  ]
  for (const [name, values, query] of cases) {
    test(name, () => {
      const { written, parsed } = roundTrip(values)
      expect(written.toString()).toBe(query)
      expect(parsed).toEqual(values)
    })
  }
})

test('params the schema does not own survive a write; a cleared field is removed', () => {
  const params = new URLSearchParams(
    'page=3&sort_by=status&time_range=7d&custom=keep&method=GET&path_exact=%2Fx'
  )
  const next = writeFilters(schema, params, { method: 'POST' })
  expect(next.get('page')).toBe('3')
  expect(next.get('sort_by')).toBe('status')
  expect(next.get('time_range')).toBe('7d')
  expect(next.get('custom')).toBe('keep')
  expect(next.get('method')).toBe('POST')
  expect(next.has('path_exact')).toBe(false)
  // The input is not mutated.
  expect(params.get('method')).toBe('GET')
})

test('invalid input is dropped, never thrown', () => {
  const parsed = parseFilters(
    schema,
    new URLSearchParams(
      [
        'status_code=abc',
        'response_time_min=900',
        'response_time_max=100',
        'method=TRACE',
        'is_bot=yes',
        'exclude_synthetic=1',
        'project_id=-4',
        'environment_id=x',
      ].join('&')
    )
  )
  expect(parsed).toEqual({})
  expect(parseFilters(schema, new URLSearchParams('status_code=700'))).toEqual(
    {}
  )
  expect(parseFilters(schema, new URLSearchParams('status_code=2.5'))).toEqual(
    {}
  )
})

test('an allowCustom enum keeps a value missing from its options', () => {
  expect(
    parseFilters(schema, new URLSearchParams('filter_country=Atlantis'))
  ).toEqual({ country: ['Atlantis'] })
})

test('with two operator params, the first declared wins and the next write drops the other', () => {
  const params = new URLSearchParams('path=%2Fapi&path_exact=%2Fapi%2Forders')
  const values = parseFilters(schema, params)
  expect(values).toEqual({ path: { op: 'contains', value: '/api' } })
  const next = writeFilters(schema, params, values)
  expect(next.toString()).toBe('path=%2Fapi')
})

test('toQuery types numbers, booleans and arrays for the SDK', () => {
  expect(
    toQuery(schema, {
      method: 'POST',
      country: ['Spain', 'France'],
      path: { op: 'is', value: '/x' },
      status_code: 500,
      response_time: { min: 500 },
      is_bot: false,
      exclude_synthetic: true,
      activity: true,
      service: '12',
    })
  ).toEqual({
    method: 'POST',
    filter_country: ['Spain', 'France'],
    path_exact: '/x',
    status_code: 500,
    response_time_min: 500,
    is_bot: false,
    exclude_synthetic: true,
    activity: 'all',
    project_id: 12,
  })
})

test('filterParams lists every owned param once', () => {
  const params = filterParams(schema)
  expect(new Set(params).size).toBe(params.length)
  expect(params).toContain('path_exact')
  expect(params).toContain('response_time_max')
  expect(params).toContain('filter_country')
})
