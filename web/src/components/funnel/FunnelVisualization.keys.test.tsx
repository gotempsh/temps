// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import type { StepConversionResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { FunnelVisualization } from './FunnelVisualization'

installBrowserWindow()
afterEach(cleanup)

// The metrics endpoint reports `step_id: 0` for every step; the order is
// what tells them apart.
const step = (
  order: number,
  name: string,
  completions: number
): StepConversionResponse =>
  ({
    step_id: 0,
    step_name: name,
    step_order: order,
    completions,
    conversion_rate: 50,
    drop_off_rate: 50,
    average_time_to_complete_seconds: 0,
  }) as StepConversionResponse

test('steps that share an id render without duplicate keys', () => {
  const errors = spyOn(console, 'error').mockImplementation(() => {})
  const view = render(
    <FunnelVisualization
      totalEntries={100}
      stepConversions={[
        step(1, 'Visit pricing', 80),
        step(2, 'Start checkout', 40),
        step(3, 'Pay', 20),
      ]}
      conversionRate={20}
      averageCompletionTime={60}
    />
  )
  const keyWarnings = errors.mock.calls.filter((call) =>
    String(call[0]).includes('same key')
  )
  errors.mockRestore()
  expect(keyWarnings).toEqual([])
  expect(view.getAllByText('Pay').length).toBeGreaterThan(0)
})
