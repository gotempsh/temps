// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { lineKeys, textLineCount, widestColumns } from './job-log-rows'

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

// Progress output rewrites its line with carriage returns; drawn in a page,
// each one starts a new line.
test('a carriage return ends a line of text, and CRLF is one line break', () => {
  expect(textLineCount('10%\r20%\r30%')).toBe(3)
  expect(textLineCount('one\r\ntwo')).toBe(2)
  expect(widestColumns(messages('10%\r20%\r100%'))).toBe(4)
  expect(widestColumns(messages('one\r\nthree'))).toBe(5)
})

test('widestColumns does not count colour codes', () => {
  const coloured = `${ESC}[38;5;120mok${ESC}[0m`
  expect(widestColumns(messages(coloured))).toBe(2)
  expect(widestColumns(messages(coloured, 'four'))).toBe(4)
  expect(widestColumns(messages('four', coloured))).toBe(4)
})

test('lineKeys gives every line its own key, its number when that is free', () => {
  const keys = lineKeys([1, 2, 2, 4, 3, 2].map((line) => ({ line })))
  expect(keys).toEqual(['1', '2', '2-1', '4', '3', '2-2'])
})
