// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { describeEnvValue, parseEnvFile } from './env-file.js'

// A multi-line value (here: a JSON blob and a YAML block holding a Base64
// key that ends in `=` padding) is one value: none of its lines may become a
// variable name, since names are sent to the server and printed.
const MULTILINE_JSON = [
  "CONFIG='{",
  '  "db": "postgres://user:example-password@db/db?sslmode=require"',
  "}'",
  'NODE_ENV=production',
].join('\n')
const MULTILINE_BASE64 = [
  'SIGNING="signing_key: |-',
  '  c2VjcmV0LXNpZ25pbmcta2V5LXRoYXQtbXVzdC1ub3QtbGVhaw==',
  '"',
  'NODE_ENV=production',
].join('\n')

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


// [line, expected value]. Rules: see `scanQuoted` in env-file.ts.
const QUOTING: Array<[string, string]> = [
  ["T=\"msg \\\"x\\\" # y\"", "msg \"x\" # y"],
  ["T=\"say \\\" # tag\"", "say \" # tag"],
  ["T=\"say \\\" # tag\" # real comment", "say \" # tag"],
  ["T=\"a\\nb\"", "a\nb"],
  // the exporters write `a<backslash><newline>b` as a, two backslashes, n, b
  ["T=\"a\\\\nb\"", "a\\\nb"],
  // single quotes are literal: backslash-n stays two characters
  ["T='a\\nb'", "a\\nb"],
  ["T='a\\nb' # c", "a\\nb"],
  ["W=\"a\" # c", "a"],
  ["W=\"a # b\" # c", "a # b"],
  ["P=\"C:\\\" # note", "\"C:\\\" # note"],
  ["P='C:\\' # note", "C:\\"],
  ["P='C:\\'", "C:\\"],
  ["Q='a\\\\' # c", "a\\\\"],
  ["R='\\'", "\\"],
  ["T='say \\' # tag'", "say \\' # tag"],
  ["T='it\\' # not a comment'", "it\\' # not a comment"],
  ["T='a # b' # c", "a # b"],
  ["T='it\\'s fine' # note", "'it\\'s fine' # note"],
  ["A='it\\'s' # it's a comment", "'it\\'s' # it's a comment"],
  ["T='it\\'s fine'", "it's fine"],
  ["X='a'b' # c", "'a'b' # c"],
  ["Y='unterminated", "'unterminated"],
  ["Z='a' b", "'a' b"],
  ["V=it's", "it's"],
  ["EMPTY= # note", ""],
  ["HASH=#abc", "#abc"],
  ["U=http://h/#frag", "http://h/#frag"],
  ["PW=pa#ss word # c", "pa#ss word"],
]

test('quoting and inline comments (table)', () => {
  for (const prefix of ['', 'export ']) {
    for (const eol of ['', '\r']) {
      for (const [line, expected] of QUOTING) {
        const name = line.slice(0, line.indexOf('='))
        expect({ line, parsed: parseEnvFile(`${prefix}${line}${eol}\n`) }).toEqual({
          line,
          parsed: { [name]: expected },
        })
      }
    }
  }
})

test('a quoted value spanning several lines is one value, never a name', () => {
  expect(parseEnvFile(MULTILINE_JSON)).toEqual({
    CONFIG: '{\n  "db": "postgres://user:example-password@db/db?sslmode=require"\n}',
    NODE_ENV: 'production',
  })
  expect(parseEnvFile(MULTILINE_BASE64)).toEqual({
    SIGNING: 'signing_key: |-\n  c2VjcmV0LXNpZ25pbmcta2V5LXRoYXQtbXVzdC1ub3QtbGVhaw==\n',
    NODE_ENV: 'production',
  })
  // CRLF files join the same way, without stray carriage returns.
  expect(parseEnvFile(MULTILINE_JSON.replaceAll('\n', '\r\n'))).toEqual({
    CONFIG: '{\n  "db": "postgres://user:example-password@db/db?sslmode=require"\n}',
    NODE_ENV: 'production',
  })
})

test('a quote no later line closes keeps the following lines as they were', () => {
  expect(parseEnvFile("Y='unterminated\nNODE_ENV=production\n")).toEqual({
    Y: "'unterminated",
    NODE_ENV: 'production',
  })
})

test('a preview of an imported value never shows any of it', () => {
  const parsed = parseEnvFile(MULTILINE_BASE64 + '\nAPI_KEY=sk-live-example-key-value\nEMPTY=')
  const preview = Object.values(parsed).map(describeEnvValue).join('\n')
  expect(preview).not.toContain('c2VjcmV0')
  expect(preview).not.toContain('signing_key')
  expect(preview).not.toContain('sk-live')
  expect(describeEnvValue(parsed.SIGNING as string)).toBe('(set, 71 characters on 3 lines)')
  expect(describeEnvValue('production')).toBe('(set, 10 characters)')
  expect(describeEnvValue('')).toBe('(empty)')
})

test('Copy as .env text from the console is read back unchanged', () => {
  // What the console's Copy as .env writes for values with backslashes
  // (`serializeEnvText` in web/src/lib/raw-env-editor.ts, pinned by a test
  // there): unquoted, or in single quotes, which every reader takes literally.
  const copied = [
    'REGEX=\\d+',
    'MATCH=\\d+ items',
    'WINDOWS=C:\\Program Files\\tools',
    'TABBED_PATH=C:\\temp files\\release',
    "HASHED='C:\\tools #1'",
    'QUOTED=\'say "hi" \\d\'',
  ].join('\n') + '\n'
  expect(parseEnvFile(copied)).toEqual({
    REGEX: '\\d+',
    MATCH: '\\d+ items',
    WINDOWS: 'C:\\Program Files\\tools',
    TABBED_PATH: 'C:\\temp files\\release',
    HASHED: 'C:\\tools #1',
    QUOTED: 'say "hi" \\d',
  })
})
