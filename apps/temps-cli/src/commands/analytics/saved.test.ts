// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeSavedInsight, parseDefinition, parseKind } from './saved'

describe('saved insights', () => {
  test('kinds are checked locally', () => {
    expect(parseKind('breakdown')).toBe('breakdown')
    expect(() => parseKind('sql')).toThrow('--kind must be one of')
  })

  test('a definition must be a JSON object with a known kind', () => {
    expect(parseDefinition('{"kind":"what_changed","metric":"error_rate"}')).toEqual({
      kind: 'what_changed',
      metric: 'error_rate',
    })
    expect(() => parseDefinition('{kind}')).toThrow('--definition is not JSON')
    expect(() => parseDefinition('[1]')).toThrow('must be a JSON object')
    expect(() => parseDefinition('{"metric":"visitors"}')).toThrow('needs a "kind"')
    expect(() => parseDefinition('{"kind":"sql"}')).toThrow('--kind must be one of')
  })

  test('a saved insight reads as its id, name, kind and operation', () => {
    expect(
      describeSavedInsight({
        id: 4,
        project_id: 12,
        name: 'Errors this week',
        description: null,
        definition: { kind: 'what_changed', metric: 'error_rate' },
        run_operation_id: 'explain_what_changed',
        run_path: '/projects/12/insights/what-changed?metric=error_rate',
        created_by: 1,
        created_at: '2026-12-06T12:00:00Z',
        updated_at: '2026-12-06T12:00:00Z',
      }),
    ).toBe('#4 Errors this week [what_changed] → explain_what_changed')
  })
})
