// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  chipString,
  chipText,
  compactCount,
  filterSummary,
  formatQuantity,
} from './format'
import { exampleFilters as schema } from './test-schema'

const field = (id: string) => schema.byId.get(id)!

test('chip text for every kind', () => {
  const cases: [string, Parameters<typeof chipText>[1], string][] = [
    ['method', 'POST', 'Method: POST'],
    ['country', ['Spain'], 'Country: Spain'],
    ['country', ['Spain', 'France'], 'Country: Spain, France'],
    ['country', ['Spain', 'France', 'Italy'], 'Country: Spain +2'],
    ['path', { op: 'is', value: '/api/orders' }, 'Path is /api/orders'],
    ['path', { op: 'contains', value: 'api' }, 'Path contains api'],
    ['status_code', 500, 'Status code: 500'],
    ['response_time', { min: 500 }, 'Response time ≥ 500 ms'],
    ['response_time', { max: 2000 }, 'Response time ≤ 2 s'],
    ['response_time', { min: 500, max: 2000 }, 'Response time 500 ms – 2 s'],
    ['is_bot', true, 'Bots only'],
    ['is_bot', false, 'No bots'],
    ['exclude_synthetic', true, 'Monitor excluded'],
    ['activity', true, 'Include inactive'],
  ]
  for (const [id, value, expected] of cases) {
    expect(chipString(chipText(field(id), value))).toBe(expected)
  }
})

test('an enum chip names the option by its label when the page loaded one', () => {
  expect(
    chipString(
      chipText(field('service'), '12', [{ value: '12', label: 'web' }])
    )
  ).toBe('Service: web')
})

test('quantities use the largest unit they reach', () => {
  const units = [
    { label: 'ms', factor: 1 },
    { label: 's', factor: 1000 },
  ]
  expect(formatQuantity(2000, units)).toBe('2 s')
  expect(formatQuantity(1500, units)).toBe('1.5 s')
  expect(formatQuantity(999, units)).toBe('999 ms')
  const bytes = [
    { label: 'B', factor: 1 },
    { label: 'KB', factor: 1024 },
    { label: 'MB', factor: 1024 * 1024 },
  ]
  expect(formatQuantity(1536, bytes)).toBe('1.5 KB')
  expect(formatQuantity(3 * 1024 * 1024, bytes)).toBe('3 MB')
})

test('the summary reads as a phrase', () => {
  expect(filterSummary([])).toBe('')
  expect(filterSummary([{ prefix: 'Status code:', value: '500' }])).toBe(
    'Status code 500'
  )
  expect(
    filterSummary([
      { prefix: 'Status code:', value: '500' },
      { prefix: 'Method:', value: 'POST' },
      { prefix: 'Response time', value: '≥ 500 ms' },
    ])
  ).toBe('Status code 500, Method POST and Response time ≥ 500 ms')
})

test('counts are compact', () => {
  expect(compactCount(412)).toBe('412')
  expect(compactCount(4200)).toBe('4.2k')
  expect(compactCount(12300)).toBe('12k')
  expect(compactCount(2_500_000)).toBe('2.5M')
})
