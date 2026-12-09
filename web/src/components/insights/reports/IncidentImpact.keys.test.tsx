// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, spyOn, test } from 'bun:test'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type {
  IncidentImpactResponse,
  IncidentMetric,
  ProjectResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { IncidentImpactView } from './IncidentImpact'

installBrowserWindow()
afterEach(cleanup)

function revenue(currency: string, during: number): IncidentMetric {
  return {
    metric: 'revenue',
    unit: 'minor_units',
    currency,
    during,
    baseline: [],
    baseline_mean: null,
    baseline_min: null,
    baseline_max: null,
    change: null,
    relative_change: null,
    estimated_shortfall: null,
    verdict: 'not_enough_data',
    verdict_reason: 'No earlier week to compare with.',
  }
}

const data: IncidentImpactResponse = {
  project_id: 4,
  baseline_weeks: 0,
  window_minutes: 30,
  method: 'Same weekday and hours in each earlier week.',
  incident: {
    label: 'Checkout API down',
    ongoing: false,
    source: 'alarm',
    id: 7,
    start: '2026-12-07T10:00:00Z',
    end: '2026-12-07T10:30:00Z',
  },
  metrics: [revenue('USD', 12_000), revenue('EUR', 34_000)],
  unavailable: [],
}

test('revenue in two currencies shows a card for each', () => {
  const errors = spyOn(console, 'error').mockImplementation(() => {})
  const view = render(
    <MemoryRouter>
      <IncidentImpactView
        project={{ id: 4, slug: 'shop' } as ProjectResponse}
        data={data}
      />
    </MemoryRouter>
  )
  const keyWarnings = errors.mock.calls.filter((call) =>
    call.some((arg) => String(arg).includes('same key'))
  )
  errors.mockRestore()
  expect(keyWarnings).toEqual([])
  expect(view.getByText('$120.00')).toBeTruthy()
  expect(view.getByText('€340.00')).toBeTruthy()
})
