// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { ExperimentView } from './ExperimentDetail'
import { experiment, results } from './fixtures.test-data'

const project = { id: 4, slug: 'shop' } as ProjectResponse

function render(node: React.ReactNode) {
  const c = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

test('a running experiment shows its leader, interval and Stop', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment()}
      results={results()}
    />
  )
  expect(html).toContain('Running')
  expect(html).toContain('Leading')
  expect(html).toContain('Control')
  expect(html).toContain('95% interval')
  expect(html).toContain('97%')
  expect(html).toContain('+37.5%')
  expect(html).toContain('100%, back to 10% when it ends')
  expect(html).toContain('Stop')
  expect(html).not.toContain('Edit')
})

test('a draft can be started or edited and has no results yet', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment({
        status: 'draft',
        started_at: null,
        ends_at: null,
      })}
      results={undefined}
      startError="The flag checkout-button already has a running experiment"
    />
  )
  expect(html).toContain('Draft')
  expect(html).toContain('Start')
  expect(html).toContain('/projects/shop/analytics/experiments/7/edit')
  expect(html).toContain('Results start once the experiment is started.')
  expect(html).toContain('Saved as a draft, but it did not start')
  expect(html).toContain('already has a running experiment')
})

test('without enough data the chance to be best is shown muted with progress', () => {
  const base = results()
  const metric = base.metrics[0]
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment()}
      results={results({
        metrics: [
          {
            ...metric,
            enough_data: false,
            leader: null,
            variants: metric.variants.map((v) => ({
              ...v,
              exposed: 40,
              converted: 3,
            })),
          },
        ],
      })}
    />
  )
  expect(html).toContain(
    'Each variant needs 100 exposed visitors and 10 conversions'
  )
  expect(html).toContain('40 of 100 exposed, 3 of 10 conversions')
  expect(html).toContain('opacity-70')
  expect(html).not.toContain('Leading')
})

test('a breach and dropped exposures are called out', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment()}
      results={results({
        exposures_dropped: 12,
        findings: [
          '12 exposures of this experiment were lost on this server (recording queue full, a failed write, or an exposure without a visitor); counts are low',
        ],
        safety: [
          {
            check: 'error_rate',
            variant: 'new-layout',
            control_value: 0.01,
            variant_value: 0.05,
            threshold: 0.02,
            breached: true,
            enough_data: true,
            detail: 'Errors rose 4 points over control',
          },
        ],
      })}
    />
  )
  // Said once, as a finding.
  expect(html.split('12 exposures').length - 1).toBe(1)
  expect(html).toContain('Breached')
  expect(html).toContain('+2 pts')
  expect(html).toContain('Errors rose 4 points over control')
})

test('a stop by the safety check says so, and hidden rules say why', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment({
        status: 'stopped',
        stop_source: 'safety_check',
        stop_reason: 'new-layout breached the error rate limit',
        stopped_at: '2026-12-03T10:00:00Z',
        replaced_rules: null,
      })}
      results={results({ status: 'stopped' })}
    />
  )
  expect(html).toContain('Stopped automatically')
  expect(html).toContain('new-layout breached the error rate limit')
  expect(html).toContain('Seeing the replaced rules needs flags:read.')
})

test('a stop that did not finish offers a retry', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment({ status: 'stopping' })}
      results={results()}
    />
  )
  expect(html).toContain('A stop did not finish.')
  expect(html).toContain('Retry stop')
})

test('replaced rules say whether each environment had an override, and if it was on', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment({
        status: 'stopped',
        stop_source: 'safety_check',
        stopped_at: '2026-12-03T10:00:00Z',
        replaced_rules: [
          { environment_id: 1, rules: [], value_json: null, enabled: true },
          { environment_id: 2, rules: [], value_json: null, enabled: null },
          {
            environment_id: 3,
            rules: [],
            value_json: '"test"',
            enabled: false,
          },
        ],
      })}
      results={results({ status: 'stopped' })}
    />
  )
  expect(html).toContain('Replaced flag rules')
  expect(html).toContain('Before')
  expect(html).toContain('>On<')
  expect(html).toContain('No override')
  expect(html).toContain('Off, served default')
})
