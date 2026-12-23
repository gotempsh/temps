// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
  within,
} from '@testing-library/react'
import type { ApiKeyListResponse, ApiKeyResponse } from '@/api/client'
import { createAppQueryClient } from '@/test/app-query-client'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import ApiKeys from './ApiKeys'

installBrowserWindow()
afterEach(() => cleanup())

const TOTAL = 120

function pageOfKeys(page: number, pageSize: number): ApiKeyResponse[] {
  return Array.from({ length: pageSize }, (_, i) => {
    const id = TOTAL - (page - 1) * pageSize - i
    return {
      id,
      name: `ci-runner-${id}`,
      key_prefix: 'tk_example',
      role_type: 'custom',
      permissions: ['projects:read'],
      is_active: true,
      status: 'active',
      expiring_soon: false,
      expires_at: '2027-12-01T00:00:00Z',
      last_used_at: null,
      created_at: '2026-01-01T00:00:00Z',
    }
  })
}

// Counts the server took over all 120 keys; no page of rows matches them.
const summary: ApiKeyListResponse['summary'] = {
  active: 97,
  expired: 15,
  inactive: 8,
  expiring_soon: 2,
  expiring_soon_days: 30,
}

function mockList() {
  const requested: Array<{ page: string | null; pageSize: string | null }> = []
  const api = mockApi({
    'GET /api-keys': (request) => {
      const params = new URL(request.url).searchParams
      requested.push({
        page: params.get('page'),
        pageSize: params.get('page_size'),
      })
      const page = Number(params.get('page') ?? 1)
      const pageSize = Number(params.get('page_size') ?? 20)
      return jsonResponse({
        api_keys: pageOfKeys(page, pageSize),
        total: TOTAL,
        summary,
        policy: {},
      } satisfies ApiKeyListResponse)
    },
  })
  return { api, requested }
}

function renderPage() {
  return render(
    <QueryClientProvider client={createAppQueryClient()}>
      <MemoryRouter initialEntries={['/settings/keys']}>
        <ApiKeys />
      </MemoryRouter>
    </QueryClientProvider>
  )
}

function statValue(view: ReturnType<typeof render>, title: string) {
  const card = view.getByText(title).closest('.rounded-xl, .rounded-lg')
  expect(card).toBeTruthy()
  return within(card as HTMLElement)
}

test('stat cards show the server totals, not the loaded page', async () => {
  const { api, requested } = mockList()
  const view = renderPage()

  expect(await view.findByText('ci-runner-120')).toBeTruthy()
  expect(requested[0]).toEqual({ page: '1', pageSize: '20' })

  expect(statValue(view, 'Total keys').getByText('120')).toBeTruthy()
  expect(statValue(view, 'Active keys').getByText('97')).toBeTruthy()
  expect(statValue(view, 'Expiring soon').getByText('2')).toBeTruthy()
  expect(
    statValue(view, 'Expiring soon').getByText('Within 30 days')
  ).toBeTruthy()
  expect(statValue(view, 'Expired').getByText('15')).toBeTruthy()
  api.restore()
})

test('the table pages through every key, newest first', async () => {
  const { api, requested } = mockList()
  const view = renderPage()
  expect(await view.findByText('ci-runner-120')).toBeTruthy()
  expect(view.queryByText('ci-runner-100')).toBeNull()

  const next = view.getAllByRole('button', { name: /next/i })[0]
  await act(async () => {
    fireEvent.click(next)
  })
  await waitFor(() =>
    expect(requested[requested.length - 1]).toEqual({
      page: '2',
      pageSize: '20',
    })
  )
  expect(await view.findByText('ci-runner-100')).toBeTruthy()
  expect(view.queryByText('ci-runner-120')).toBeNull()
  api.restore()
})

test('the table shows it is loading while the next page is fetched', async () => {
  let release: () => void = () => {}
  const gate = new Promise<void>((resolve) => {
    release = resolve
  })
  const api = mockApi({
    'GET /api-keys': async (request) => {
      const params = new URL(request.url).searchParams
      const page = Number(params.get('page') ?? 1)
      if (page === 2) await gate
      return jsonResponse({
        api_keys: pageOfKeys(page, 20),
        total: TOTAL,
        summary,
        policy: {},
      } satisfies ApiKeyListResponse)
    },
  })
  const view = renderPage()
  expect(await view.findByText('ci-runner-120')).toBeTruthy()

  await act(async () => {
    fireEvent.click(view.getAllByRole('button', { name: /next/i })[0])
  })
  // The previous page's rows are not shown as if they were page 2.
  await waitFor(() => expect(view.queryByText('ci-runner-120')).toBeNull())
  expect(view.getByRole('table').getAttribute('aria-busy')).toBe('true')
  // The cards keep the totals while the page loads.
  expect(statValue(view, 'Total keys').getByText('120')).toBeTruthy()

  release()
  expect(await view.findByText('ci-runner-100')).toBeTruthy()
  expect(view.getByRole('table').getAttribute('aria-busy')).toBe('false')
  api.restore()
})

test('a page that fails to load keeps the pager so the user can go back', async () => {
  const api = mockApi({
    'GET /api-keys': (request) => {
      const page = Number(new URL(request.url).searchParams.get('page') ?? 1)
      if (page === 2) {
        return jsonResponse(
          { title: 'Service unavailable', status: 503, detail: 'try again' },
          503
        )
      }
      return jsonResponse({
        api_keys: pageOfKeys(page, 20),
        total: TOTAL,
        summary,
        policy: {},
      } satisfies ApiKeyListResponse)
    },
  })
  const view = renderPage()
  expect(await view.findByText('ci-runner-120')).toBeTruthy()

  await act(async () => {
    fireEvent.click(view.getAllByRole('button', { name: /next/i })[0])
  })
  expect(await view.findByRole('button', { name: /retry/i })).toBeTruthy()
  // The cards still show the last totals that loaded.
  expect(statValue(view, 'Total keys').getByText('120')).toBeTruthy()

  // The pager is still there, and Previous returns to the page that loaded.
  await act(async () => {
    fireEvent.click(view.getAllByRole('button', { name: /previous/i })[0])
  })
  expect(await view.findByText('ci-runner-120')).toBeTruthy()
  api.restore()
})
