// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import {
  composeCheckHostState,
  effectiveDisabledChecks,
  nextDisabledChecks,
} from './compose-security-host-policy'

describe('composeCheckHostState', () => {
  test('a check the host does not pin is the project’s to decide', () => {
    expect(composeCheckHostState('gpu', ['gpu'], ['privileged'])).toBe('free')
    expect(composeCheckHostState('gpu', [], [])).toBe('free')
  })

  test('a pinned check is locked, and a stored exception for it is inactive', () => {
    expect(composeCheckHostState('privileged', [], ['privileged'])).toBe(
      'pinned'
    )
    expect(
      composeCheckHostState('privileged', ['privileged'], ['privileged'])
    ).toBe('inactive_exception')
  })
})

describe('effectiveDisabledChecks', () => {
  test('drops exceptions the host pins and keeps the rest', () => {
    expect(
      effectiveDisabledChecks(['privileged', 'gpu'], ['privileged'])
    ).toEqual(['gpu'])
    expect(effectiveDisabledChecks(['gpu'], [])).toEqual(['gpu'])
  })
})

describe('nextDisabledChecks', () => {
  test('turning a free check off adds it once', () => {
    expect(nextDisabledChecks(['gpu'], { id: 'gpu', enforce: false })).toEqual([
      'gpu',
    ])
    expect(nextDisabledChecks([], { id: 'gpu', enforce: false })).toEqual([
      'gpu',
    ])
  })

  test('turning a check on removes it', () => {
    expect(
      nextDisabledChecks(['gpu', 'sysctls'], { id: 'gpu', enforce: true })
    ).toEqual(['sysctls'])
  })

  test('every other stored exception is sent back, so an unrelated save deletes none', () => {
    expect(
      nextDisabledChecks(['privileged', 'gpu'], {
        id: 'sysctls',
        enforce: false,
      })
    ).toEqual(['privileged', 'gpu', 'sysctls'])
    expect(
      nextDisabledChecks(['privileged', 'gpu'], { id: 'gpu', enforce: true })
    ).toEqual(['privileged'])
  })
})
