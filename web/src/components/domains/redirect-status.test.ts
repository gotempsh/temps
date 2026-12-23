// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { effectiveRedirectStatus } from './redirect-status'

describe('effectiveRedirectStatus', () => {
  test('a stored redirect code is the one answered', () => {
    for (const code of [301, 302, 303, 307, 308]) {
      expect(effectiveRedirectStatus(code)).toBe(code)
    }
  })

  test('no code, or one that is no redirect, is answered with 301', () => {
    for (const code of [null, undefined, 0, 200, 404]) {
      expect(effectiveRedirectStatus(code)).toBe(301)
    }
  })
})
