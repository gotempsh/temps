// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { explicitProject } from './project.js'

describe('sandbox attach-project --project', () => {
  test('an empty project is refused instead of becoming the linked one', () => {
    expect(() => explicitProject('')).toThrow('--project cannot be empty')
    expect(() => explicitProject('   ')).toThrow('--project cannot be empty')
  })

  test('no flag keeps the linked-project default, and a named project is kept', () => {
    expect(explicitProject(undefined)).toBeUndefined()
    expect(explicitProject('recipes')).toBe('recipes')
    expect(explicitProject('7')).toBe('7')
  })
})
