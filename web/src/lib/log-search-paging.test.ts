// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import { formatSearchedBackTo, logPagingState } from './log-search-paging'

describe('logPagingState', () => {
  test('no page yet has nothing more and is not stalled', () => {
    expect(logPagingState(undefined)).toEqual({
      hasMore: false,
      partial: false,
      searchedBackTo: null,
      stalled: false,
    })
  })

  test('a page without a cursor is the end of the window', () => {
    const state = logPagingState({
      lines: [1, 2],
      next_cursor: null,
      partial: false,
    })
    expect(state.hasMore).toBe(false)
    expect(state.stalled).toBe(false)
  })

  test('a full page with a cursor has more and keeps auto-loading', () => {
    const state = logPagingState({
      lines: [1, 2],
      next_cursor: 'c',
      partial: false,
    })
    expect(state).toEqual({
      hasMore: true,
      partial: false,
      searchedBackTo: null,
      stalled: false,
    })
  })

  test('an empty partial page is not the end: it stalls and says how far it got', () => {
    // The budget ran out before any match; the cursor resumes the scan. This
    // used to render as "Beginning of logs" / "No logs found".
    const state = logPagingState({
      lines: [],
      next_cursor: 'c',
      partial: true,
      scanned_back_to: '2026-11-30T11:15:00Z',
    })
    expect(state).toEqual({
      hasMore: true,
      partial: true,
      searchedBackTo: '2026-11-30T11:15:00Z',
      stalled: true,
    })
  })

  test('a partial page with lines is a lower bound but still auto-loads', () => {
    const state = logPagingState({
      lines: [1],
      next_cursor: 'c',
      partial: true,
      scanned_back_to: '2026-11-30T11:15:00Z',
    })
    expect(state.partial).toBe(true)
    expect(state.stalled).toBe(false)
  })

  test('scanned_back_to is ignored on a page that is not partial', () => {
    const state = logPagingState({
      lines: [1],
      next_cursor: 'c',
      partial: false,
      scanned_back_to: '2026-11-30T11:15:00Z',
    })
    expect(state.searchedBackTo).toBeNull()
  })
})

describe('formatSearchedBackTo', () => {
  test('falls back to the raw value when it is not a date', () => {
    expect(formatSearchedBackTo('not a date')).toBe('not a date')
  })

  test('formats a valid instant', () => {
    expect(formatSearchedBackTo('2026-11-30T11:15:00Z')).not.toBe(
      '2026-11-30T11:15:00Z'
    )
  })
})
