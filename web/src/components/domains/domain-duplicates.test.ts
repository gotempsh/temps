// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  countDuplicates,
  duplicateLabel,
  isDuplicateDomain,
} from './domain-duplicates'

test('a superseded row is labelled with the name it duplicates', () => {
  const duplicate = { duplicate_of: 'app.example.com' }
  expect(isDuplicateDomain(duplicate)).toBe(true)
  expect(duplicateLabel(duplicate)).toBe('Duplicate of app.example.com')
})

test('a live row has no duplicate label', () => {
  for (const live of [{ duplicate_of: null }, { duplicate_of: undefined }]) {
    expect(isDuplicateDomain(live)).toBe(false)
    expect(duplicateLabel(live)).toBeNull()
  }
})

test('duplicates are counted for the note above the list', () => {
  expect(
    countDuplicates([
      { duplicate_of: 'a.example.com' },
      { duplicate_of: null },
      { duplicate_of: 'b.example.com' },
    ])
  ).toBe(2)
  expect(countDuplicates([])).toBe(0)
})
