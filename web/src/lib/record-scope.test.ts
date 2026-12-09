// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  describeRecordScope,
  formatRecordScope,
  MAX_RECORD_SCOPE_ENTRIES,
  parseRecordScope,
  recordScopeSchema,
  recordScopeUnsupportedReason,
  sameRecordScope,
} from './record-scope'

test('parses domains separated by commas, spaces or lines', () => {
  expect(
    parseRecordScope(' Apps.Example.COM., web.example.org\napps.example.com ')
  ).toEqual({
    entries: ['apps.example.com', 'web.example.org'],
    invalid: [],
  })
  expect(parseRecordScope('')).toEqual({ entries: [], invalid: [] })
  expect(parseRecordScope(undefined)).toEqual({ entries: [], invalid: [] })
})

test('what is not a domain is reported as typed', () => {
  expect(
    parseRecordScope(
      '*.apps.example.com, apps, -x.example.com, a_b.example.com'
    ).invalid
  ).toEqual(['*.apps.example.com', 'apps', '-x.example.com', 'a_b.example.com'])
})

test('the schema accepts an empty scope and refuses a bad entry', () => {
  expect(recordScopeSchema.safeParse('').success).toBe(true)
  expect(recordScopeSchema.safeParse(undefined).success).toBe(true)
  expect(recordScopeSchema.safeParse('apps.example.com').success).toBe(true)
  const bad = recordScopeSchema.safeParse('*.apps.example.com')
  expect(bad.success).toBe(false)
  expect(bad.error?.issues[0]?.message).toBe(
    'Not a domain like apps.example.com: *.apps.example.com.'
  )
  const many = Array.from(
    { length: MAX_RECORD_SCOPE_ENTRIES + 1 },
    (_, i) => `s${i}.example.com`
  ).join(',')
  expect(recordScopeSchema.safeParse(many).success).toBe(false)
})

test('says what the provider may change', () => {
  expect(describeRecordScope([])).toBe('Every record in its managed zones')
  expect(describeRecordScope(undefined)).toBe(
    'Every record in its managed zones'
  )
  expect(describeRecordScope(['apps.example.com'])).toBe(
    'Only records under apps.example.com'
  )
  expect(formatRecordScope(['apps.example.com', 'web.example.org'])).toBe(
    'apps.example.com, web.example.org'
  )
})

test('compares scopes whatever their order', () => {
  expect(
    sameRecordScope(
      ['b.example.com', 'a.example.com'],
      ['a.example.com', 'b.example.com']
    )
  ).toBe(true)
  expect(sameRecordScope([], undefined)).toBe(true)
  expect(sameRecordScope(['a.example.com'], [])).toBe(false)
})

test('a whole-zone writer and a manual provider cannot be scoped', () => {
  expect(recordScopeUnsupportedReason('namecheap')).toContain(
    'every record in a zone at once'
  )
  expect(recordScopeUnsupportedReason('Manual')).toContain('manual provider')
})

test('a per-record provider can be scoped', () => {
  for (const type of ['cloudflare', 'route53', 'powerdns', undefined]) {
    expect(recordScopeUnsupportedReason(type)).toBeUndefined()
  }
})
