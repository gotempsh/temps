// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { matchShortcuts } from './filter-match'
import { exampleFilters as schema } from './test-schema'

const offered = (shortcuts: ReturnType<typeof matchShortcuts>) =>
  shortcuts.map(({ field, option }) => `${field.id}=${option.value}`)

test('value shortcuts come from the static options of enum fields', () => {
  expect(offered(matchShortcuts(schema, 'dele'))).toEqual(['method=DELETE'])
  expect(matchShortcuts(schema, 'd')).toEqual([])
})

test('a list the page narrowed is the one the shortcuts offer', () => {
  const narrowed = { method: { options: [{ value: 'GET' }] } }
  expect(matchShortcuts(schema, 'dele', {}, narrowed)).toEqual([])
  expect(offered(matchShortcuts(schema, 'get', {}, narrowed))).toEqual([
    'method=GET',
  ])
})
