// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeCause } from './what-changed'

describe('what changed', () => {
  test('a cause reads as its score, kind, title and evidence', () => {
    expect(
      describeCause({
        kind: 'error_group',
        id: '7',
        title: 'TypeError: x is undefined',
        at: null,
        score: 0.4567,
        evidence: '120 events, up from 3',
        before: 3,
        after: 120,
        impact: null,
        api_path: '/projects/1/error-groups/7',
      }),
    ).toBe('0.46  error group: TypeError: x is undefined. 120 events, up from 3')
  })
})
