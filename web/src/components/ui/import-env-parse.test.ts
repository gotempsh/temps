// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { serializeEnvText } from '@/lib/raw-env-editor'
import { describeImportErrors, parseImportedEnv } from './import-env-parse'

/** How `temps envs vars export` writes a value (environments/index.ts). */
function cliExportLine(key: string, value: string): string {
  const escaped =
    value.includes('\n') || value.includes('"')
      ? `"${value.replace(/"/g, '\\"').replace(/\n/g, '\\n')}"`
      : value.includes(' ') || value.includes('#')
        ? `"${value}"`
        : value
  return `${key}=${escaped}`
}

function importedValues(content: string): Record<string, string> {
  const { variables, errors } = parseImportedEnv(content)
  expect(errors).toEqual([])
  return Object.fromEntries(variables.map((v) => [v.key, v.value]))
}

test('an export prefix is not part of the variable name', () => {
  const { variables, errors } = parseImportedEnv(
    'export API_URL=https://example.test\nexport TOKEN_X="abc"\nPLAIN=1\n'
  )
  expect(errors).toEqual([])
  expect(variables.map((v) => v.key)).toEqual(['API_URL', 'TOKEN_X', 'PLAIN'])
  expect(variables.map((v) => v.value)).toEqual([
    'https://example.test',
    'abc',
    '1',
  ])
})

test('comments, blank lines and quoted multi-line values follow the raw editor', () => {
  const { variables, errors } = parseImportedEnv(
    '# comment\n\nNPM_RC="line1\nline2"\nSINGLE=\'a b\' # note\nBARE=value # inline\n'
  )
  expect(errors).toEqual([])
  expect(variables).toEqual([
    { key: 'NPM_RC', value: 'line1\nline2', selected: true },
    { key: 'SINGLE', value: 'a b', selected: true },
    { key: 'BARE', value: 'value', selected: true },
  ])
})

test('a key set twice is reported once instead of being imported twice', () => {
  const { variables, errors } = parseImportedEnv('A=1\nA=2\n')
  expect(variables).toEqual([{ key: 'A', value: '1', selected: true }])
  expect(errors).toEqual([{ line: 2, message: 'A is already set on line 1' }])
})

test('existing keys start unselected', () => {
  const { variables } = parseImportedEnv(
    'DATABASE_URL=x\nNEW=y\n',
    new Set(['DATABASE_URL'])
  )
  expect(variables.map((v) => v.selected)).toEqual([false, true])
})

test('malformed lines are reported with their line number', () => {
  const { variables, errors } = parseImportedEnv('GOOD=1\nnot a pair\n=x\n')
  expect(variables.map((v) => v.key)).toEqual(['GOOD'])
  expect(errors.map((e) => e.line)).toEqual([2, 3])
  expect(describeImportErrors(errors)).toBe(
    'Line 2: Expected KEY=value (and 1 more line)'
  )
  expect(describeImportErrors([])).toBe('')
})

test('escapes in double quotes decode as the CLI reads them', () => {
  const { variables, errors } = parseImportedEnv(
    'NPM_RC="//registry.example.test/:_authToken=x\\nalways-auth=true"\n'
  )
  expect(errors).toEqual([])
  expect(variables[0].value).toBe(
    '//registry.example.test/:_authToken=x\nalways-auth=true'
  )
})

test('a CLI-exported path keeps its backslashes as written', () => {
  // `temps envs vars export` quotes a value with a space and leaves its
  // backslashes alone, so `\t` and `\r` here are part of the path.
  const { variables, errors } = parseImportedEnv(
    'DIR="C:\\Program Files\\tools\\release"\n'
  )
  expect(errors).toEqual([])
  expect(variables[0].value).toBe('C:\\Program Files\\tools\\release')
})

test('double-quoted escapes decode only what the CLI exporter writes', () => {
  const { variables, errors } = parseImportedEnv(
    [
      'QUOTED="say \\"hi\\" and it\\\'s"',
      'BACKSLASH_NEWLINE="ends with\\\\nnext"',
      'OTHERS="tab\\there\\\\double"',
      "SINGLE='C:\\temp\\new'",
    ].join('\n') + '\n'
  )
  expect(errors).toEqual([])
  expect(variables.map((v) => v.value)).toEqual([
    'say "hi" and it\'s',
    'ends with\\\nnext',
    'tab\\there\\\\double',
    'C:\\temp\\new',
  ])
})

test("the console's Copy as .env imports every value unchanged", () => {
  const values = {
    REGEX: '\\d+\\s',
    WINDOWS_DIR: 'C:\\Program Files\\tools',
    LITERAL_ESCAPE: 'a\\nb',
    MULTI_LINE: 'line1\nline2',
    TABBED: 'a\tb',
    QUOTED: 'say "hi" # not a comment',
  }
  const copied = serializeEnvText(
    Object.entries(values).map(([key, value]) => ({ key, value }))
  )
  expect(importedValues(copied)).toEqual(values)
})

test('a temps envs vars export file imports every value unchanged', () => {
  const values = {
    WINDOWS_DIR: 'C:\\Program Files\\tools\\release',
    REGEX: '\\d+\\s',
    MULTI_LINE: 'line1\nline2',
    QUOTED: 'say "hi"',
    HASH: 'a # b',
  }
  const exported =
    Object.entries(values)
      .map(([key, value]) => cliExportLine(key, value))
      .join('\n') + '\n'
  expect(importedValues(exported)).toEqual(values)
})

test('a quoted value followed by stray text is reported, never offered', () => {
  const { variables, errors } = parseImportedEnv(
    'GREETING="hello"suffix\nGOOD=ok\n'
  )
  expect(variables.map((v) => v.key)).toEqual(['GOOD'])
  expect(errors).toEqual([
    { line: 1, message: 'Unexpected text after the closing " of GREETING' },
  ])
})

test('an exported JSON value the parser cannot read is not imported cut short', () => {
  // The exporter escapes a quote but not the backslash already before it,
  // so the value appears to close early.
  const json = JSON.stringify({ message: 'say "hi"' })
  const { variables, errors } = parseImportedEnv(
    `${cliExportLine('CONFIG', json)}\nGOOD=ok\n`
  )
  expect(variables.map((v) => v.key)).toEqual(['GOOD'])
  expect(errors.map((e) => e.line)).toEqual([1])
})
