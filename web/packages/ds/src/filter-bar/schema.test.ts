// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { defineFilters } from './schema'
import type { FilterField } from './types'

const method: FilterField = {
  id: 'method',
  label: 'Method',
  group: 'Request',
  kind: 'enum',
  options: [{ value: 'GET' }],
}
const path: FilterField = {
  id: 'path',
  label: 'Path',
  group: 'Request',
  kind: 'text',
  operators: { contains: 'path', is: 'path_exact' },
}

test('a preset value inside the options is accepted', () => {
  expect(() =>
    defineFilters({
      groups: ['Request'],
      fields: [method],
      presets: [{ id: 'x', label: 'X', field: 'method', value: 'GET' }],
    })
  ).not.toThrow()
})

test('a valid schema is frozen and indexed by id', () => {
  const schema = defineFilters({ groups: ['Request'], fields: [method, path] })
  expect(Object.isFrozen(schema)).toBe(true)
  expect(schema.byId.get('path')).toBe(path)
})

test.each([
  [
    'a duplicate id',
    () => defineFilters({ groups: ['Request'], fields: [method, method] }),
    /duplicate field id "method"/,
  ],
  [
    'two fields claiming one URL parameter',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method, { ...path, id: 'p', operators: { is: 'method' } }],
      }),
    /both claim URL parameter "method"/,
  ],
  [
    'a group missing from groups',
    () => defineFilters({ groups: ['Other'], fields: [method] }),
    /not in groups/,
  ],
  [
    'a preset naming an unknown field',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        presets: [{ id: 'x', label: 'X', field: 'nope', value: 'GET' }],
      }),
    /unknown field "nope"/,
  ],
  [
    'a preset value the field cannot take',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        presets: [{ id: 'x', label: 'X', field: 'method', value: true }],
      }),
    /cannot take/,
  ],
  [
    // The codec would drop it on write, so the preset could never turn on.
    'a preset value outside the options of an enum without allowCustom',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        presets: [{ id: 'x', label: 'X', field: 'method', value: 'TRACE' }],
      }),
    /cannot take/,
  ],
  [
    'more than three presets',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        presets: [1, 2, 3, 4].map((n) => ({
          id: `p${n}`,
          label: `P${n}`,
          field: 'method',
          value: 'GET',
        })),
      }),
    /at most 3/,
  ],
  [
    'a search naming an unknown field',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        search: { field: 'nope', operator: 'contains', placeholder: 'x' },
      }),
    /search names unknown field/,
  ],
  [
    'a search on a field that is not text',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [method],
        search: { field: 'method', operator: 'contains', placeholder: 'x' },
      }),
    /must be a text field/,
  ],
  [
    'a search operator the field does not declare',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [path],
        search: { field: 'path', operator: 'is_not', placeholder: 'x' },
      }),
    /must be a text field with the "is_not" operator/,
  ],
  [
    'resets naming an unknown field',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [{ ...method, resets: ['ghost'] }],
      }),
    /resets unknown field "ghost"/,
  ],
  [
    'a range whose first unit is not the API unit',
    () =>
      defineFilters({
        groups: ['Request'],
        fields: [
          {
            id: 'rt',
            label: 'Response time',
            group: 'Request',
            kind: 'number-range',
            minParam: 'min',
            maxParam: 'max',
            units: [{ label: 's', factor: 1000 }],
          },
        ],
      }),
    /factor 1/,
  ],
])('defineFilters throws on %s', (_name, build, message) => {
  expect(build).toThrow(message)
})
