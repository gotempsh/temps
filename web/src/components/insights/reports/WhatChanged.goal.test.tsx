// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, screen, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ProjectResponse } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { WhatChanged } from './WhatChanged'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 4, slug: 'shop' } as ProjectResponse
const window = { start: '2026-12-06T12:00:00Z', end: '2026-12-07T12:00:00Z' }

test('conversion names the goal the server explained, not "every goal"', async () => {
  const mock = mockApi({
    'GET /projects/4/analytics/goals': () =>
      jsonResponse({
        items: [
          { id: 7, name: 'Signup' },
          { id: 8, name: 'Purchase' },
        ],
        page: 1,
        page_size: 100,
        total: 2,
      }),
    'GET /projects/4/insights/what-changed': () =>
      jsonResponse({
        project_id: 4,
        metric: 'conversion',
        goal_id: 8,
        direction: 'worse',
        window,
        previous_window: window,
        candidates_considered: 0,
        scoring: 'Closer in time ranks higher.',
        unavailable: [],
        causes: [],
      }),
  })
  render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/?metric=conversion']}>
        <WhatChanged project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  const goal = await screen.findByRole('combobox', { name: 'Goal' })
  await waitFor(() => expect(goal.textContent).toContain('Purchase'))
  expect(goal.textContent).not.toContain('Every goal')
  mock.restore()
})
