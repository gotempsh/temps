// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import type { ImpactComparison } from '@/api/client/types.gen'
import { ImpactComparisonTable } from './ImpactComparisonTable'

const window = (value: number | null) => ({
  start: '2026-12-01T00:00:00Z',
  end: '2026-12-02T00:00:00Z',
  sample_size: 1200,
  value,
})

const errorRate: ImpactComparison = {
  metric: 'error_rate',
  unit: 'ratio',
  before: window(0.01),
  after: window(0.025),
  baseline: [],
  absolute_change: 0.015,
  relative_change: 1.5,
  interval: { lower: 0.008, upper: 0.022, method: 'normal_approximation' },
  verdict: 'regressed',
  verdict_reason: 'The error rate rose by 1.5 points, outside chance.',
}

test('a comparison shows before, after, change, interval and verdict', () => {
  const html = renderToStaticMarkup(
    <MemoryRouter>
      <ImpactComparisonTable
        comparisons={[errorRate]}
        unavailable={[]}
        projectSlug="shop"
      />
    </MemoryRouter>
  )
  expect(html).toContain('Error rate')
  expect(html).toContain('1.0%')
  expect(html).toContain('2.5%')
  expect(html).toContain('+1.5 pts')
  expect(html).toContain('+0.8 to +2.2 pts (95%)')
  expect(html).toContain('Regressed')
  expect(html).toContain('outside chance')
})

test('on a narrow table the change folds under the metric', () => {
  const html = renderToStaticMarkup(
    <MemoryRouter>
      <ImpactComparisonTable
        comparisons={[errorRate]}
        unavailable={[]}
        projectSlug="shop"
      />
    </MemoryRouter>
  )
  // The Change column hides below @md; the metric cell repeats it there.
  expect(html).toMatch(/class="[^"]*@md:hidden[^"]*">\+1\.5 pts/)
  expect(html).toMatch(/class="[^"]*hidden @md:table-cell/)
})

test('an unavailable metric stays as a row that links to its setup', () => {
  const html = renderToStaticMarkup(
    <MemoryRouter>
      <ImpactComparisonTable
        comparisons={[]}
        unavailable={[
          {
            metric: 'conversion',
            reason: 'The project defines no conversion goals',
          },
          { metric: 'revenue', reason: 'No revenue integration' },
        ]}
        projectSlug="shop"
      />
    </MemoryRouter>
  )
  expect(html).toContain('The project defines no conversion goals')
  expect(html).toContain('href="/projects/shop/analytics/conversions"')
  expect(html).toContain('href="/projects/shop/revenue"')
  expect(html).toContain('Not available')
})
