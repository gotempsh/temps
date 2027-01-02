// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { GettingStartedItem } from '@/hooks/useGettingStarted'
import { nextIncompleteGettingStartedItem } from './onboarding-next-step'

function step(
  key: GettingStartedItem['key'],
  done: boolean
): GettingStartedItem {
  return {
    key,
    done,
    href: `/${key}`,
  }
}

describe('dashboard onboarding next step', () => {
  test('shows the first incomplete step in checklist order', () => {
    expect(
      nextIncompleteGettingStartedItem([
        step('ai', true),
        step('git', false),
        step('domain', false),
      ])?.key
    ).toBe('git')
  })

  test('returns no step when setup is complete', () => {
    expect(
      nextIncompleteGettingStartedItem([step('ai', true), step('git', true)])
    ).toBeUndefined()
  })
})
