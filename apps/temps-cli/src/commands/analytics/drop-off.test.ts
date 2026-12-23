// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { describeDropOff, describeShare } from './drop-off'

describe('describeDropOff', () => {
  test('puts the findings first, then the evidence', () => {
    const lines = describeDropOff({
      project_id: 1,
      funnel_id: 3,
      funnel_name: 'Checkout',
      step: 1,
      step_name: 'view_cart',
      next_step_name: 'pay',
      window_start: '2026-11-01T00:00:00Z',
      window_end: '2026-12-01T00:00:00Z',
      reached: 4,
      continued: 2,
      dropped: 2,
      sampled_continued: 2,
      sampled_dropped: 2,
      errors: [
        {
          error_group_id: 9,
          title: 'TypeError: card is undefined',
          continued_sessions: 0,
          dropped_sessions: 2,
          continued_share: 0,
          dropped_share: 1,
          difference: 1,
          api_path: '/projects/1/error-groups/9',
        },
      ],
      latency: null,
      browsers: [{ value: 'Safari', continued_share: 0, dropped_share: 1, difference: 1 }],
      devices: [],
      replays: {
        continued: [],
        dropped: [{ id: 4, visitor_id: 7, session_replay_id: 'r-1' }],
      },
      unavailable: [{ section: 'latency', reason: 'Request logs are stored in ClickHouse' }],
      findings: ['2 of 4 sessions (50.0%) stopped at view_cart before pay'],
    })
    expect(lines).toEqual([
      '2 of 4 sessions (50.0%) stopped at view_cart before pay',
      'Errors:',
      '  TypeError: card is undefined (group 9): 100.0% of dropped, 0.0% of continued',
      'Browsers: Safari: 100.0% of dropped, 0.0% of continued',
      'Replays of dropped sessions: r-1',
      'latency unavailable: Request logs are stored in ClickHouse',
    ])
  })

  test('describes a share', () => {
    expect(describeShare({ value: 'mobile', continued_share: 0.25, dropped_share: 0.5, difference: 0.25 })).toBe(
      'mobile: 50.0% of dropped, 25.0% of continued',
    )
  })
})
