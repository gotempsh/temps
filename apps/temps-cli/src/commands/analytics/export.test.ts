// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { MAX_EXPORT_ROWS, parseAfterId, parseLevel, parseMaxRows } from './export'

describe('export', () => {
  test('max rows are bounded locally', () => {
    expect(parseMaxRows('5000')).toBe(5000)
    expect(() => parseMaxRows(String(MAX_EXPORT_ROWS + 1))).toThrow('at most')
    expect(() => parseMaxRows('0')).toThrow()
  })

  test('a resume id needs the start it belongs to', () => {
    expect(parseAfterId(undefined, undefined)).toBeUndefined()
    expect(parseAfterId('42', '2026-11-01T00:00:00Z')).toBe(42)
    expect(() => parseAfterId('42', undefined)).toThrow('--after-id needs --start')
    expect(() => parseAfterId('0', '2026-11-01T00:00:00Z')).toThrow()
  })

  test('aggregation levels are checked locally', () => {
    expect(parseLevel('visitors')).toBe('visitors')
    expect(() => parseLevel('pages')).toThrow('--level must be one of')
  })
})
