// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { VARIABLES_PER_PAGE, rowsOnPage, variablePage } from './variable-pages'

describe('variablePage', () => {
  test('a page outside the list, or not a number, lands on a page that exists', () => {
    expect(variablePage(null, 500)).toEqual({ page: 1, totalPages: 10 })
    expect(variablePage('3', 500)).toEqual({ page: 3, totalPages: 10 })
    expect(variablePage('99', 500).page).toBe(10)
    expect(variablePage('0', 500).page).toBe(1)
    expect(variablePage('-2', 500).page).toBe(1)
    expect(variablePage('last', 500).page).toBe(1)
  })

  test('an empty list and a full page are one page', () => {
    expect(variablePage(null, 0).totalPages).toBe(1)
    expect(variablePage(null, VARIABLES_PER_PAGE).totalPages).toBe(1)
    expect(variablePage(null, VARIABLES_PER_PAGE + 1).totalPages).toBe(2)
  })
})

describe('rowsOnPage', () => {
  const numbers = (count: number) => Array.from({ length: count }, (_, i) => i)

  test('two lists in a row fill the pages without a gap or a repeat', () => {
    const first = numbers(60)
    const second = numbers(70)
    const seen = [1, 2, 3].map((page) => [
      rowsOnPage(first, page).length,
      rowsOnPage(second, page, first.length).length,
    ])

    expect(seen).toEqual([
      [50, 0],
      [10, 40],
      [0, 30],
    ])
    expect(rowsOnPage(second, 2, first.length)[0]).toBe(0)
    expect(rowsOnPage(second, 3, first.length)[0]).toBe(40)
  })
})
