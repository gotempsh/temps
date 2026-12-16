// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { dataCommandHint } from './hints.js'

describe('data command hints', () => {
  test('quotes each POSIX argument separately and leaves ordinary names readable', () => {
    expect(dataCommandHint('info', 'billing-db')).toBe('temps data info billing-db')
    expect(dataCommandHint('rows', 'orders db', 'app/sales & marketing', "today's orders")).toBe(
      `temps data rows --path 'app/sales & marketing' 'orders db' 'today'\\''s orders'`,
    )
    expect(dataCommandHint('tables', 'orders', 'app/$quarter')).toBe(
      "temps data tables --path 'app/$quarter' orders",
    )
  })

  test('separates option-like names from flags', () => {
    expect(dataCommandHint('containers', '-reports')).toBe('temps data containers -- -reports')
    expect(dataCommandHint('rows', 'orders', 'app/public', '--summary')).toBe(
      'temps data rows --path app/public -- orders --summary',
    )
  })

  test('does not suggest another object if a name cannot be displayed faithfully', () => {
    expect(dataCommandHint('rows', 'orders', 'app/public', 'line\nbreak')).toBe('temps data rows --help')
    expect(dataCommandHint('tables', 'orders', 'app/\u202ereports')).toBe('temps data tables --help')
  })
})
