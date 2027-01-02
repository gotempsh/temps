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

test('a line keeps its key when a filter or the cap takes away the one it repeats', () => {
  const [first, second, third] = [42, 42, 43].map((line) => ({ line }))
  expect(lineKeys([first, second, third])).toEqual(['42', '42-1', '43'])

  expect(lineKeys([second, third])).toEqual(['42-1', '43'])
  expect(lineKeys([first, second, third])).toEqual(['42', '42-1', '43'])
})

test('a line first seen without the one before it keeps its key once both show', () => {
  const [first, second] = [42, 42].map((line) => ({ line }))
  expect(lineKeys([second])).toEqual(['42'])

  const keys = lineKeys([first, second])
  expect(keys[1]).toBe('42')
  expect(keys[0]).not.toBe('42')
})

test('two lines given a key while the other was hidden do not share it', () => {
  const [first, second, third] = [1, 1, 2].map((line) => ({ line }))
  lineKeys([first, third])
  lineKeys([second, third])

  const keys = lineKeys([first, second, third])
  expect(keys).toEqual(['1', '1-1', '2'])
  // And from then on each keeps its own.
  expect(lineKeys([second, third])).toEqual(['1-1', '2'])
  expect(lineKeys([first, second, third])).toEqual(keys)
})
