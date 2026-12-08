// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { autoResolveHint, autoResolvedLine } from './auto-resolve'

describe('auto-resolve copy', () => {
  test('the group line names the window', () => {
    expect(autoResolvedLine(168)).toBe(
      'Resolved automatically after 7 days without events. A new event reopens it.'
    )
    expect(autoResolvedLine(36)).toContain('after 36 hours without events')
  })

  test('the hint speaks only when auto-resolve is off and 20+ issues are quiet', () => {
    expect(autoResolveHint({ after_hours: null, would_resolve: 34 })).toBe(
      '34 issues have had no events for 7 days. Auto-resolve would close them, and any issue quiet for 7 days from now on; a new event reopens it.'
    )
    expect(autoResolveHint({ after_hours: null, would_resolve: 19 })).toBeNull()
    expect(autoResolveHint({ after_hours: 168, would_resolve: 34 })).toBeNull()
  })
})
