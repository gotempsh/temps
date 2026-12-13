// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { parseEnvFile } from './env-file.js'

test('strips the shell-style export prefix from names', () => {
  expect(parseEnvFile('export API_KEY=abc\nexport DB_URL="postgres://x"\nPLAIN=1\n')).toEqual({
    API_KEY: 'abc',
    DB_URL: 'postgres://x',
    PLAIN: '1',
  })
})

test('handles tabs after export, comments and quotes', () => {
  const parsed = parseEnvFile(
    ['# c', 'export\tA=1 # note', "B='x # y'", 'C="a b" # tail', 'D=http://h/#frag', 'exportX=2'].join('\n')
  )
  expect(parsed).toEqual({ A: '1', B: 'x # y', C: 'a b', D: 'http://h/#frag', exportX: '2' })
})

test('an inline comment after an empty value leaves it empty', () => {
  expect(parseEnvFile('EMPTY= # note\nHASH=#abc')).toEqual({ EMPTY: '', HASH: '#abc' })
})

test('an escaped apostrophe in a single-quoted value before a comment', () => {
  expect(parseEnvFile("T='it\\'s fine' # note")).toEqual({ T: "it's fine" })
})

test('a trailing backslash in a single-quoted value stays literal before a comment', () => {
  expect(parseEnvFile("P='C:\\' # note\nQ='C:\\'")).toEqual({ P: 'C:\\', Q: 'C:\\' })
})

test('single quotes: a backslash before the closing quote, with and without a comment', () => {
  const cases: Array<[string, string]> = [
    ["P='C:\\' # note", 'C:\\'],
    ["P='C:\\'", 'C:\\'],
    ["T='it\\'s fine' # note", "it's fine"],
    ["T='it\\'s fine'", "it's fine"],
    ["Q='a\\\\' # c", 'a\\\\'],
    ["R='\\'", '\\'],
    ["R='\\' # c", '\\'],
    ['T="say \\" # tag"', 'say " # tag'],
    ["T='it\\'s' # it's", "it's"],
    ['P="C:\\" # note', 'C:\\'],
    ['P="C:\\"', 'C:\\'],
    ['T="say \\"hi\\"" # c', 'say "hi"'],
  ]
  for (const [line, expected] of cases) {
    expect(parseEnvFile(line)).toEqual({ [line[0] as string]: expected })
  }
})
