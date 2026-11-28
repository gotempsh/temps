// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  buildEnvPatch,
  envPlaceholder,
  formatEnvText,
  isObjectSchemaProperty,
  parseEnvText,
  readEnvOverrides,
} from './env-overrides'

describe('env overrides', () => {
  test('recognises the object-typed env schema property', () => {
    expect(isObjectSchemaProperty({ type: ['object', 'null'] })).toBe(true)
    expect(isObjectSchemaProperty({ type: 'object' })).toBe(true)
    expect(isObjectSchemaProperty({ type: ['string', 'null'] })).toBe(false)
    expect(isObjectSchemaProperty({})).toBe(false)
  })

  test('placeholder comes from the schema example', () => {
    expect(
      envPlaceholder({
        examples: [{ TZ: 'Europe/Madrid', MALLOC_ARENA_MAX: '2' }],
      })
    ).toBe('MALLOC_ARENA_MAX=2\nTZ=Europe/Madrid')
    expect(envPlaceholder({})).toBe('TZ=Europe/Madrid')
  })

  test('round-trips stored overrides through the text editor', () => {
    const stored = readEnvOverrides({
      RUSTFS_OBS_USE_STDOUT: 'false',
      RUSTFS_OBS_ENDPOINT_HEADERS: '***',
      junk: { nested: true },
    })
    const text = formatEnvText(stored)
    expect(text).toBe(
      'RUSTFS_OBS_ENDPOINT_HEADERS=***\nRUSTFS_OBS_USE_STDOUT=false'
    )
    expect(parseEnvText(text)).toEqual({ ok: true, overrides: stored })
  })

  test('keeps everything after the first = and skips comments', () => {
    expect(
      parseEnvText('# comment\n\nRUSTFS_OBS_ENDPOINT=http://c:4318/?a=b\n')
    ).toEqual({
      ok: true,
      overrides: { RUSTFS_OBS_ENDPOINT: 'http://c:4318/?a=b' },
    })
  })

  test('reports the line of a malformed or duplicated entry', () => {
    expect(parseEnvText('A=1\nnovalue')).toEqual({
      ok: false,
      error: 'Line 2: expected KEY=VALUE',
    })
    expect(parseEnvText('A=1\nA=2')).toEqual({
      ok: false,
      error: 'Line 2: A is set twice',
    })
  })

  test('patch sets changes, removes deleted names and leaves masked secrets as ***', () => {
    const before = { A: '1', SECRET_HEADERS: '***', GONE: 'x' }
    const after = { A: '2', SECRET_HEADERS: '***', NEW: 'y' }
    expect(buildEnvPatch(before, after)).toEqual({
      A: '2',
      NEW: 'y',
      GONE: null,
    })
  })

  test('no change sends nothing; removing every line clears', () => {
    expect(buildEnvPatch({ A: '1' }, { A: '1' })).toBeUndefined()
    expect(buildEnvPatch({}, {})).toBeUndefined()
    expect(buildEnvPatch({ A: '1' }, {})).toBeNull()
  })
})
