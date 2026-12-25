// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import {
  countDuplicates,
  deleteConsequences,
  duplicateLabel,
  isDuplicateDomain,
  isServedWildcard,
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

test('deleting says whether the row is the duplicate or the domain in use', () => {
  const duplicate = deleteConsequences({
    id: 9,
    duplicate_of: 'app.example.com',
  })
  expect(duplicate).toContain('duplicate with ID 9')
  expect(duplicate).toContain('the domain in use is not touched')
  expect(duplicate).toContain('its certificate order')
  expect(duplicate).toContain('TXT records in your DNS provider')
  const live = deleteConsequences({ id: 7, duplicate_of: null })
  expect(live).toContain('the domain in use (ID 7)')
  expect(live).toContain('All TLS certificates')
})

test('a wildcard set aside as a duplicate serves nothing', () => {
  const wildcard = { is_wildcard: true, status: 'active' }
  expect(isServedWildcard(wildcard)).toBe(true)
  expect(
    isServedWildcard({ ...wildcard, status: 'active_renewal_failed' })
  ).toBe(true)
  expect(isServedWildcard({ ...wildcard, status: 'pending' })).toBe(false)
  expect(isServedWildcard({ ...wildcard, is_wildcard: false })).toBe(false)
  expect(isServedWildcard({ ...wildcard, duplicate_of: '*.example.com' })).toBe(
    false
  )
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
