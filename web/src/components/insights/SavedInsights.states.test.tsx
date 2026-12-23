// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { listSavedInsightsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  ProjectResponse,
  SavedInsightResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { hubClient, renderHub } from './InsightsHub.test-data'
import { InsightsHub } from './InsightsHub'

installBrowserWindow()
afterEach(cleanup)

const project = { id: 4, slug: 'shop' } as ProjectResponse

function insight(
  over: Partial<SavedInsightResponse> = {}
): SavedInsightResponse {
  return {
    id: 8,
    project_id: 4,
    name: 'Checkout drop-off',
    description: 'Step 2 of checkout',
    definition: {
      kind: 'funnel_drop_off',
      funnel_id: 7,
      step: 2,
      window_days: 14,
    },
    created_at: '2026-12-01T10:00:00Z',
    updated_at: '2026-12-01T10:00:00Z',
    run_operation_id: 'explain_funnel_drop_off',
    run_path: '/projects/4/funnels/7/drop-off?step=2',
    ...over,
  }
}

test('a saved insight opens its report', () => {
  const html = renderHub(
    hubClient({ items: [insight()], total: 1, total_pages: 1 })
  )
  expect(html).toContain('Checkout drop-off')
  expect(html).toContain(
    'href="/projects/shop/analytics/funnels/7?step=2&amp;days=14"'
  )
  expect(html).toContain('Funnel drop-off')
})

test('a breakdown no page shows stays as plain text', () => {
  const html = renderHub(
    hubClient({
      items: [
        insight({
          name: 'Browser versions',
          definition: { kind: 'breakdown', group_by: 'browser_version' },
        }),
      ],
      total: 1,
      total_pages: 1,
    })
  )
  expect(html).toContain('No console page shows this report')
})

test('nothing saved yet says how to save one', () => {
  expect(renderHub(hubClient())).toContain('No saved insight yet')
})

test('a failure offers a retry', () => {
  const c = hubClient()
  const key = listSavedInsightsOptions({
    path: { project_id: 4 },
    query: { kind: undefined, page: 1, page_size: 20 },
  }).queryKey
  c.getQueryCache()
    .find({ queryKey: key })
    ?.setState({
      status: 'error',
      data: undefined,
      error: { status: 500, detail: 'boom' } as unknown as Error,
      fetchStatus: 'idle',
    })
  expect(renderHub(c)).toContain('Retry')
})

test('delete asks first, then removes the saved insight', async () => {
  let deleted = false
  const mock = mockApi({
    'GET /projects/4/saved-insights': () =>
      jsonResponse({
        items: deleted ? [] : [insight()],
        page: 1,
        page_size: 20,
        total: deleted ? 0 : 1,
        total_pages: deleted ? 0 : 1,
      }),
    'DELETE /projects/4/saved-insights/8': () => {
      deleted = true
      return new Response(null, { status: 204 })
    },
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <InsightsHub project={project} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  fireEvent.pointerDown(
    await view.findByRole('button', { name: 'Actions for Checkout drop-off' }),
    { button: 0, pointerType: 'mouse' }
  )
  fireEvent.click(await view.findByRole('menuitem', { name: 'Delete' }))
  const dialog = await view.findByRole('alertdialog')
  expect(deleted).toBe(false)
  fireEvent.click(within(dialog).getByRole('button', { name: /Delete/ }))
  await waitFor(() => expect(deleted).toBe(true))
  expect(await view.findByText('No saved insight yet')).toBeTruthy()
  mock.restore()
})
