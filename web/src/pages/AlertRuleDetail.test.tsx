// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import type {
  AlertRuleFireResponse,
  AlertRuleResponse,
} from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { AlertRuleDetail } from './AlertRuleDetail'

installBrowserWindow()
afterEach(cleanup)

const RULE = '/projects/3/error-alert-rules/4'
const FIRES = `${RULE}/fires`

const rule = (
  overrides: Partial<AlertRuleResponse> = {}
): AlertRuleResponse => ({
  id: 4,
  project_id: 3,
  name: 'Checkout errors',
  enabled: true,
  trigger_type: 'frequency',
  trigger_config: { count: 10, window_minutes: 5 },
  notification_priority: 'High',
  cooldown_minutes: 30,
  open_issue: false,
  fires_24h: 0,
  last_fired_at: null,
  fire_retention_days: 30,
  created_at: '2026-12-01T00:00:00Z',
  updated_at: '2026-12-01T00:00:00Z',
  ...overrides,
})

const fire = (id: number): AlertRuleFireResponse => ({
  id,
  group_id: 100 + id,
  group_short_id: `SHOP-${100 + id}`,
  group_title: `TypeError ${id}`,
  group_status: 'unresolved',
  fired_at: '2026-12-06T10:00:00Z',
  notification_sent: id % 2 === 0,
  notification_error:
    id % 2 === 0
      ? null
      : 'No notification provider is configured for error alerts',
})

function renderRule(
  queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  }),
  ruleSegment = '4'
) {
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter
        initialEntries={[`/projects/shop/errors/alert-rules/${ruleSegment}`]}
      >
        <Routes>
          <Route
            path="/projects/shop/errors/alert-rules/:ruleId"
            element={<AlertRuleDetail projectId={3} projectSlug="shop" />}
          />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

describe('AlertRuleDetail', () => {
  test('lists recent fires, each linked to its issue', async () => {
    mockApi({
      [`GET ${RULE}`]: () =>
        jsonResponse(
          rule({ last_fired_at: '2026-12-06T10:00:00Z', fires_24h: 2 })
        ),
      [`GET ${FIRES}`]: () =>
        jsonResponse({
          data: [fire(1), fire(2)],
          page: 1,
          page_size: 20,
          total_count: 2,
        }),
    })
    const view = renderRule()
    const link = await view.findByRole('link', { name: 'TypeError 1' })
    expect(link.getAttribute('href')).toBe('/projects/shop/errors/101')
    expect(view.getByText('SHOP-101')).toBeTruthy()
    expect(view.getAllByText('Sent').length).toBeGreaterThan(0)
    expect(view.getAllByText('Not sent').length).toBeGreaterThan(0)
    // A fire that was not sent says why.
    expect(
      view.getAllByText(
        'No notification provider is configured for error alerts'
      ).length
    ).toBeGreaterThan(0)
    expect(view.getByText('Enabled')).toBeTruthy()
    expect(
      view.getByRole('link', { name: 'Edit rule' }).getAttribute('href')
    ).toBe('/projects/shop/errors/alert-rules/4/edit')
  })

  test('while the rule loads, the page says so over a skeleton', () => {
    mockApi({
      [`GET ${RULE}`]: () => new Promise<Response>(() => undefined),
      [`GET ${FIRES}`]: () => new Promise<Response>(() => undefined),
    })
    const view = renderRule()
    const loading = view.getByRole('status', { name: 'Loading the alert rule' })
    expect(loading.textContent).toContain('Loading the alert rule…')
    expect(loading.querySelectorAll('.animate-pulse').length).toBeGreaterThan(0)
  })

  test('a failed refresh keeps the fires and says they are stale', async () => {
    let failing = false
    mockApi({
      [`GET ${RULE}`]: () => jsonResponse(rule()),
      [`GET ${FIRES}`]: () =>
        failing
          ? jsonResponse({ title: 'Database unavailable' }, 500)
          : jsonResponse({
              data: [fire(1)],
              page: 1,
              page_size: 20,
              total_count: 1,
            }),
    })
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = renderRule(queryClient)
    expect(await view.findByRole('link', { name: 'TypeError 1' })).toBeTruthy()
    failing = true
    await queryClient.refetchQueries()
    expect(await view.findByText(/stale/)).toBeTruthy()
    expect(view.getByRole('link', { name: 'TypeError 1' })).toBeTruthy()
  })

  test('a rule that never fired says when it would, and how long fires are kept', async () => {
    mockApi({
      [`GET ${RULE}`]: () => jsonResponse(rule()),
      [`GET ${FIRES}`]: () =>
        jsonResponse({ data: [], page: 1, page_size: 20, total_count: 0 }),
    })
    const view = renderRule()
    expect(await view.findByText('This rule has not fired yet')).toBeTruthy()
    expect(
      view.getByText(
        'Fires when an issue gets 10 events in 5 min. Fires are kept for 30 days.'
      )
    ).toBeTruthy()
    expect(view.getByText('Never fired')).toBeTruthy()
  })

  test('pages through fires 20 at a time', async () => {
    const pages: string[] = []
    mockApi({
      [`GET ${RULE}`]: () => jsonResponse(rule()),
      [`GET ${FIRES}`]: (request) => {
        const page = new URL(request.url).searchParams.get('page') ?? '1'
        pages.push(page)
        return jsonResponse({
          data: [fire(Number(page))],
          page: Number(page),
          page_size: 20,
          total_count: 45,
        })
      },
    })
    const view = renderRule()
    await view.findByRole('link', { name: 'TypeError 1' })
    fireEvent.click(view.getAllByRole('button', { name: /next/i })[0])
    await view.findByRole('link', { name: 'TypeError 2' })
    expect(pages).toEqual(['1', '2'])
  })

  test('a deleted rule says so, with the way back to all rules', async () => {
    mockApi({
      [`GET ${RULE}`]: () => jsonResponse({ title: 'Not Found' }, 404),
      [`GET ${FIRES}`]: () => jsonResponse({ title: 'Not Found' }, 404),
    })
    const view = renderRule()
    expect(
      await view.findByText('This alert rule no longer exists')
    ).toBeTruthy()
    expect(
      view.getByRole('link', { name: 'All rules' }).getAttribute('href')
    ).toBe('/projects/shop/errors/alert-rules')
  })

  test('a link with no rule number says so instead of loading', async () => {
    const api = mockApi({})
    const view = renderRule(undefined, 'abc')
    expect(await view.findByText('No alert rule abc')).toBeTruthy()
    expect(
      view.getByRole('link', { name: 'All rules' }).getAttribute('href')
    ).toBe('/projects/shop/errors/alert-rules')
    expect(view.queryByRole('status')).toBeNull()
    expect(api.calls).toEqual([])
  })
})
