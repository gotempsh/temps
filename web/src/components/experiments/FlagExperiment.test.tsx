// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { listExperimentsOptions } from '@/api/client/@tanstack/react-query.gen'
import { ExperimentBadge, FlagExperimentSection } from './FlagExperiment'
import type { FlagResponse } from '@/api/client/types.gen'
import { experiment, flag } from './fixtures.test-data'

function render(c: QueryClient, node: React.ReactNode) {
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

function client() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

const stoppedKey = listExperimentsOptions({
  path: { project_id: 4 },
  query: { status: 'stopped', page_size: 100 },
}).queryKey

test('a running experiment links to its results from the row and the sheet', () => {
  const c = client()
  expect(
    render(c, <ExperimentBadge projectSlug="shop" experiment={experiment()} />)
  ).toContain('Experiment running')
  const html = render(
    c,
    <FlagExperimentSection
      projectId={4}
      projectSlug="shop"
      flag={flag()}
      running={experiment()}
    />
  )
  expect(html).toContain('Checkout copy')
  expect(html).toContain('View results')
  expect(html).toContain('/projects/shop/analytics/experiments/7')
})

test('a flag with variants offers to start one, else says what it needs', () => {
  const c = client()
  c.setQueryData(stoppedKey, { items: [], page: 1, page_size: 100, total: 0 })
  expect(
    render(
      c,
      <FlagExperimentSection
        projectId={4}
        projectSlug="shop"
        flag={flag()}
        running={undefined}
      />
    )
  ).toContain('/projects/shop/analytics/experiments/new?flag=checkout-button')
  expect(
    render(
      c,
      <FlagExperimentSection
        projectId={4}
        projectSlug="shop"
        flag={flag({ variants: [{ key: 'on', value: true }] })}
        running={undefined}
      />
    )
  ).toContain('Add two variants to run an experiment.')
})

test('a stop that replaced the rules is called out', () => {
  const c = client()
  c.setQueryData(stoppedKey, {
    items: [
      experiment({
        status: 'stopped',
        stopped_at: '2026-12-03T10:00:00Z',
        replaced_rules: [{ environment_id: 1, rules: [] }],
      }),
    ],
    page: 1,
    page_size: 100,
    total: 1,
  })
  type Environment = FlagResponse['environments'][number]
  // What the stop left in the environment it wrote: no rules, the override
  // on, the control's value, saved a moment after `stopped_at`.
  const servingControl: Environment = {
    environment_id: 1,
    enabled: true,
    rules: [],
    rules_valid: true,
    value: 'control',
    updated_at: '2026-12-03T10:00:00.004Z',
  }
  const section = (environments: Environment[]) =>
    render(
      c,
      <FlagExperimentSection
        projectId={4}
        projectSlug="shop"
        flag={flag({ environments })}
        running={undefined}
      />
    )
  // Untouched since the stop: its own write is not an edit.
  const untouched = section([servingControl])
  expect(untouched).toContain('set this flag to serve control.')
  expect(untouched).toContain('Its rules have not changed since.')
  expect(untouched).toContain('View experiment')
  // Edited after: the stop is history, not what the flag serves now.
  const edited = section([
    {
      ...servingControl,
      value: 'new-layout',
      updated_at: '2026-12-04T09:00:00Z',
    },
  ])
  expect(edited).toContain('The flag has been edited since.')
  expect(edited).not.toContain('now serves control')
})
