// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { initialEnvironment } from './domainFormEnvironment'

const environments = [{ id: 3 }, { id: 9 }]

test('a new domain starts on the environment Add domain was opened from', () => {
  expect(initialEnvironment(undefined, 9, environments)).toBe('9')
})

test('opened from nowhere in particular, it starts on the first environment', () => {
  expect(initialEnvironment(undefined, undefined, environments)).toBe('3')
})

test('an environment that is not one of the project falls back to the first', () => {
  expect(initialEnvironment(undefined, 42, environments)).toBe('3')
})

test('a domain being edited keeps its own environment', () => {
  expect(initialEnvironment(9, 3, environments)).toBe('9')
})

test('with no environment there is nothing to select', () => {
  expect(initialEnvironment(undefined, 9, [])).toBe('')
  expect(initialEnvironment(undefined, undefined, undefined)).toBe('')
})
