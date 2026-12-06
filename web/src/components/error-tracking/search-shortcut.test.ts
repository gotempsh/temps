// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  lookupOutcome,
  matchShortId,
  parseSearchShortcut,
} from './search-shortcut'

describe('parseSearchShortcut', () => {
  test('a 32-hex event ID, with or without dashes, opens the event', () => {
    const id = '0123456789abcdef0123456789ABCDEF'
    expect(parseSearchShortcut(id)).toEqual({
      kind: 'event',
      eventId: id.toLowerCase(),
    })
    expect(
      parseSearchShortcut(' 01234567-89ab-cdef-0123-456789abcdef ')
    ).toEqual({ kind: 'event', eventId: '0123456789abcdef0123456789abcdef' })
  })

  test('a short ID opens the group', () => {
    expect(parseSearchShortcut('shop-12')).toEqual({
      kind: 'short_id',
      value: 'SHOP-12',
    })
    expect(parseSearchShortcut('my-api-7')).toEqual({
      kind: 'short_id',
      value: 'MY-API-7',
    })
  })

  test('free text stays a text search', () => {
    expect(parseSearchShortcut('')).toBeNull()
    expect(parseSearchShortcut('TypeError: x is undefined')).toBeNull()
    expect(parseSearchShortcut('timeout')).toBeNull()
    expect(parseSearchShortcut('abc123')).toBeNull()
    expect(parseSearchShortcut('-12')).toBeNull()
  })
})

describe('matchShortId', () => {
  const groups = [
    { id: 1, short_id: 'SHOP-1' },
    { id: 12, short_id: 'SHOP-12' },
    { id: 3, short_id: null },
  ]

  test('only an exact match counts', () => {
    expect(matchShortId(groups, 'shop-12')?.id).toBe(12)
    expect(matchShortId(groups, 'SHOP-1')?.id).toBe(1)
    expect(matchShortId(groups, 'SHOP-2')).toBeNull()
  })
})

describe('lookupOutcome', () => {
  const pick = (data: { id: number } | null) => data

  test('a found record opens it', () => {
    expect(
      lookupOutcome({ data: { id: 7 }, response: { status: 200 } }, pick)
    ).toEqual({ kind: 'found', value: { id: 7 } })
  })

  test('a 404, or an answer naming nothing, is missing', () => {
    expect(
      lookupOutcome(
        { error: { title: 'Not Found' }, response: { status: 404 } },
        pick
      )
    ).toEqual({ kind: 'missing' })
    expect(
      lookupOutcome({ data: null, response: { status: 200 } }, pick)
    ).toEqual({ kind: 'missing' })
  })

  test('a refusal or a server failure is a failure, never missing', () => {
    expect(
      lookupOutcome(
        { error: { title: 'Forbidden' }, response: { status: 403 } },
        pick
      )
    ).toEqual({ kind: 'failed', status: 403 })
    expect(
      lookupOutcome(
        { error: { title: 'Internal' }, response: { status: 500 } },
        pick
      )
    ).toEqual({ kind: 'failed', status: 500 })
    expect(lookupOutcome({}, pick)).toEqual({
      kind: 'failed',
      status: undefined,
    })
  })
})
