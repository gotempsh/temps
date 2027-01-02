// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { textLineCount, widestColumns } from './log-text-size'

const ESC = String.fromCharCode(27)
const messages = (...list: string[]) => list.map((message) => ({ message }))

test('textLineCount counts line breaks', () => {
  expect(textLineCount('')).toBe(1)
  expect(textLineCount('one')).toBe(1)
  expect(textLineCount('one\ntwo\n\nfour')).toBe(4)
})

test('widestColumns measures the widest line of text', () => {
  expect(widestColumns([])).toBe(0)
  expect(widestColumns(messages('abc', 'abcdef', 'a'))).toBe(6)
  expect(widestColumns(messages('abc\nabcdefgh\nab'))).toBe(8)
})

test('widestColumns does not count colour codes', () => {
  const coloured = `${ESC}[38;5;120mok${ESC}[0m`
  expect(widestColumns(messages(coloured))).toBe(2)
  expect(widestColumns(messages(coloured, 'four'))).toBe(4)
  expect(widestColumns(messages('four', coloured))).toBe(4)
})
