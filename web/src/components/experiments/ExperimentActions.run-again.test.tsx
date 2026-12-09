// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import type {
  ExperimentResponse,
  ProjectResponse,
} from '@/api/client/types.gen'
import { ExperimentActions } from './ExperimentActions'
import { ExperimentView } from './ExperimentDetail'
import {
  consoleReason,
  exposureFact,
  runAgainToast,
  secondaryGoalsFact,
  unavailableSectionLabel,
} from './experiment-data'
import { experiment, results } from './fixtures.test-data'

const project = { id: 4, slug: 'shop' } as ProjectResponse

function render(node: React.ReactNode) {
  const c = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  return renderToStaticMarkup(
    <QueryClientProvider client={c}>
      <MemoryRouter>{node}</MemoryRouter>
    </QueryClientProvider>
  )
}

const statuses: [ExperimentResponse['status'], string[], string[]][] = [
  ['draft', ['Start', 'Edit'], ['Run again', 'Stop']],
  ['running', ['Stop'], ['Run again', 'Start']],
  ['stopping', [], ['Run again', 'Start', 'Stop']],
  ['stopped', ['Run again'], ['Start', 'Stop', 'Edit']],
  ['completed', ['Run again'], ['Start', 'Stop', 'Edit']],
]

for (const [status, shown, hidden] of statuses) {
  test(`a ${status} experiment offers ${shown.join(', ') || 'no action'} in its header`, () => {
    const html = render(
      <ExperimentActions
        project={project}
        experiment={experiment({ status })}
      />
    )
    const action = (label: string) => new RegExp(`>${label}</(button|a)>`)
    for (const label of shown) expect(html).toMatch(action(label))
    for (const label of hidden) expect(html).not.toMatch(action(label))
  })
}

test('a stopped experiment says how to run it again where the stop is explained', () => {
  const html = render(
    <ExperimentView
      project={project}
      experiment={experiment({
        status: 'stopped',
        stop_source: 'user',
        stop_reason: 'Enough data',
        stopped_at: '2026-12-03T10:00:00Z',
        replaced_rules: [],
      })}
      results={results({ status: 'stopped' })}
    />
  )
  // Once in the header, once beside the reason.
  expect(html.split('>Run again</button>').length - 1).toBe(2)
})

test('the copy toast names the source, and lists what did not carry over', () => {
  expect(runAgainToast('Checkout', [])).toEqual({
    message: 'Draft copied from Checkout; review and start it',
  })
  expect(
    runAgainToast('Checkout', [
      'Secondary goal 9 was deleted',
      'Pick a primary metric',
    ])
  ).toEqual({
    message: 'Draft copied from Checkout; review and start it',
    description: 'To fix: Secondary goal 9 was deleted; Pick a primary metric',
  })
})

test('after a stop the exposure fact says the flag is back to its own rate', () => {
  const stopped = experiment({
    status: 'stopped',
    exposure_sample_rate: 1,
    previous_exposure_sample_rate: 0.1,
  })
  expect(exposureFact(stopped)).toBe('100% while it ran, now 10%')
  expect(exposureFact({ ...stopped, status: 'running' })).toBe(
    '100%, back to 10% when it ends'
  )
})

test('secondary goals are listed by name, and a deleted one by its id', () => {
  expect(secondaryGoalsFact([], [])).toBeNull()
  expect(secondaryGoalsFact([2, 9], [{ id: 2, name: 'Purchase' }])).toBe(
    'Purchase, Goal 9'
  )
})

test('an unavailable results section reads as words, without an API path', () => {
  expect(unavailableSectionLabel('ai_cost')).toBe('AI cost')
  expect(unavailableSectionLabel('revenue_per_visitor')).toBe(
    'Revenue per visitor'
  )
  expect(
    consoleReason(
      'Cost per person is under Insights, AI cost (API: /projects/3/insights/ai-cost/customers)'
    )
  ).toBe('Cost per person is under Insights, AI cost')
})
