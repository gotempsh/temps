// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  fixesLine,
  releaseFormSchema,
  resolveReleaseFields,
} from './resolve-target'

describe('resolveReleaseFields', () => {
  test('at most one release field is set for each target', () => {
    expect(resolveReleaseFields({ kind: 'now' })).toEqual({
      in_next_release: false,
      in_current_release: false,
      in_release: null,
    })
    expect(resolveReleaseFields({ kind: 'next_release' })).toEqual({
      in_next_release: true,
      in_current_release: false,
      in_release: null,
    })
    expect(resolveReleaseFields({ kind: 'current_release' })).toEqual({
      in_next_release: false,
      in_current_release: true,
      in_release: null,
    })
    expect(
      resolveReleaseFields({ kind: 'release', release: ' 2.4.1 ' })
    ).toEqual({
      in_next_release: false,
      in_current_release: false,
      in_release: '2.4.1',
    })
  })
})

describe('releaseFormSchema', () => {
  test('a release is 1 to 250 characters', () => {
    expect(releaseFormSchema.safeParse({ release: '  ' }).success).toBe(false)
    expect(
      releaseFormSchema.safeParse({ release: 'a'.repeat(251) }).success
    ).toBe(false)
    expect(releaseFormSchema.parse({ release: ' abc1234 ' })).toEqual({
      release: 'abc1234',
    })
  })
})

test('the commit line that resolves a group names its short ID', () => {
  expect(fixesLine('SHOP-12')).toBe('Fixes SHOP-12')
})
