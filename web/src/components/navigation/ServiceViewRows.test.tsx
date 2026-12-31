// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { SidebarProvider } from '@/components/ui/sidebar'
import { setProjectTourActive } from '@/lib/project-tour'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { CompactServiceViews, ServiceViewRows } from './ServiceViewRows'
import { SIMPLE, isAreaOn } from '@/lib/console-areas/areas'
import { readConsoleAreas, writeConsoleAreas } from '@/lib/console-areas/store'

installBrowserWindow()
afterEach(() => {
  cleanup()
  setProjectTourActive(false)
  window.localStorage.clear()
})

/**
 * What the service holds: page views, its custom domains, and what
 * reachability last said about whether visitors can get to it.
 */
function mockUse(use: {
  analytics?: boolean
  domains?: { domain: string; status: string }[]
  reach?: { state: string; reachable: number; total: number }
}) {
  return mockApi({
    'GET /projects/7/has-events': () =>
      jsonResponse({ has_events: use.analytics ?? false }),
    'GET /projects/7/custom-domains': () =>
      jsonResponse({
        domains: (use.domains ?? []).map((domain, id) => ({ id, ...domain })),
      }),
    'GET /monitors-health/projects': () =>
      jsonResponse({
        projects: {
          '7': {
            project_id: 7,
            status: 'operational',
            reachable: use.reach ?? null,
          },
        },
      }),
  })
}

function renderRows(route: string, sourceType = 'git') {
  const navigated: string[] = []
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={[`/projects/synthetic-api/${route}`]}>
        <SidebarProvider>
          <ul aria-label="synthetic-api views">
            <ServiceViewRows
              service={{
                id: 7,
                slug: 'synthetic-api',
                source_type: sourceType,
              }}
              onNavigate={() => navigated.push('navigated')}
            />
          </ul>
        </SidebarProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  return { view, navigated, list: view.getByRole('list') }
}

/** The view rows; the service's Domains row is listed after them. */
const titles = (list: HTMLElement) =>
  [...list.querySelectorAll('a[data-view]')].map((a) => a.textContent)

/** The Domains row, name and state, once it says `text`. */
const domainsRow = (list: HTMLElement, text: string) =>
  waitFor(() => {
    const row = list.querySelector('a[data-view="domains"]')
    expect(row?.textContent).toBe(text)
    return row as HTMLElement
  })

test("a service's views are the everyday rows under it, then Settings and Domains", () => {
  mockUse({ analytics: true })
  const { list } = renderRows('deployments')
  expect(titles(list)).toEqual([
    'Overview',
    'Deployments',
    'Logs',
    'Errors',
    'Variables',
    'Analytics',
    'Settings',
    'Domains',
  ])
  expect(list.querySelector('[aria-current="page"]')?.textContent).toBe(
    'Deployments'
  )
})

test('a page of a view held by another marks the view holding it', () => {
  mockApi({})
  for (const [route, row] of [
    ['metrics/dashboards', 'Overview'],
    ['monitors', 'Overview'],
    ['traces', 'Logs'],
  ]) {
    const { list } = renderRows(route)
    const current = list.querySelector('[aria-current]')
    expect(current?.textContent).toBe(row)
    expect(current?.getAttribute('aria-current')).toBe('true')
    cleanup()
  }
})

test('a page below a view keeps the view marked, as the place it is in', () => {
  mockApi({})
  const { list } = renderRows('errors/42')
  const errors = list.querySelector('[aria-current]')
  expect(errors?.textContent).toBe('Errors')
  expect(errors?.getAttribute('aria-current')).toBe('true')
})

test('Analytics is a row once the service receives page views; until then it is under Add', async () => {
  mockUse({ analytics: false })
  const { view, list, navigated } = renderRows('deployments')
  await waitFor(() => expect(titles(list)).not.toContain('Analytics'))
  fireEvent.pointerDown(view.getByRole('button', { name: 'Add a view' }), {
    button: 0,
    ctrlKey: false,
  })
  const menu = await view.findByRole('menu')
  const links = [...menu.querySelectorAll('a')]
  expect(links.map((a) => a.getAttribute('href'))).toEqual([
    '/projects/synthetic-api/analytics',
  ])
  // It says what is missing.
  expect(menu.textContent).toContain('No page view received yet.')
  // Choosing it closes a phone's drawer like any other row.
  fireEvent.click(links[0])
  expect(navigated).toEqual(['navigated'])
})

test('nothing is hidden on a guess: unanswered, every view is a row', () => {
  mockApi({})
  const { view, list } = renderRows('deployments')
  expect(titles(list)).toContain('Analytics')
  expect(view.queryByRole('button', { name: 'Add a view' })).toBeNull()
})

test('the view shown keeps its row even when it holds nothing', async () => {
  const api = mockUse({ analytics: false })
  const { list } = renderRows('analytics')
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/has-events')).toBe(true)
  )
  expect(list.querySelector('[aria-current="page"]')?.textContent).toBe(
    'Analytics'
  )
})

test('a service with custom domains has one Domains row, last, saying how many are in trouble', async () => {
  mockUse({
    domains: [
      { domain: 'shop.example.test', status: 'active' },
      { domain: 'www.shop.example.test', status: 'pending' },
      { domain: 'old.example.test', status: 'pending_dns' },
    ],
  })
  const { list } = renderRows('deployments')
  // Reachability has not judged it yet: the domains' own states answer.
  await waitFor(() => expect(titles(list)).toContain('Domains2 pending'))
  // One row, whatever the number of domains, after the views; no
  // hostname that would not fit.
  expect(titles(list)[titles(list).length - 1]).toBe('Domains2 pending')
  expect(list.textContent).not.toContain('example.test')
  expect(
    list.querySelector('a[data-view="domains"]')?.getAttribute('href')
  ).toBe('/projects/synthetic-api/domains')
})

test('the Domains row keeps the environment chosen in the bar', async () => {
  mockUse({ domains: [{ domain: 'shop.example.test', status: 'active' }] })
  const { list } = renderRows('deployments?env=staging')
  await waitFor(() =>
    expect(
      list.querySelector('a[data-view="domains"]')?.getAttribute('href')
    ).toBe('/projects/synthetic-api/domains?env=staging')
  )
})

test('the Domains row carries the mark on its page, not the Overview', async () => {
  mockUse({ domains: [{ domain: 'shop.example.test', status: 'active' }] })
  const { list } = renderRows('domains')
  const row = await domainsRow(list, 'DomainsActive')
  expect(row.getAttribute('aria-current')).toBe('page')
  expect(
    [...list.querySelectorAll('[aria-current]')].map((a) => a.textContent)
  ).toEqual(['DomainsActive'])
})

test('the Domains row says whether visitors can get to the service', async () => {
  for (const [reach, text] of [
    [{ state: 'reachable', reachable: 2, total: 2 }, 'DomainsReachable'],
    [
      { state: 'partly_reachable', reachable: 1, total: 2 },
      'Domains1 of 2 reachable',
    ],
    [
      { state: 'not_reachable', reachable: 0, total: 2 },
      'DomainsNot reachable',
    ],
  ] as const) {
    // Its domains' certificates are fine: the row is about getting in.
    mockUse({
      reach,
      domains: [{ domain: 'shop.example.test', status: 'active' }],
    })
    const { list } = renderRows('deployments')
    await domainsRow(list, text)
    cleanup()
  }
})

test('a domain in trouble is still said on the Domains row of a service visitors can reach', async () => {
  // Reachability does not judge a certificate: a renewal that failed must
  // not disappear behind "Reachable".
  mockUse({
    reach: { state: 'reachable', reachable: 1, total: 1 },
    domains: [
      { domain: 'shop.example.test', status: 'active' },
      { domain: 'www.shop.example.test', status: 'active_renewal_failed' },
    ],
  })
  const { list } = renderRows('deployments')
  await domainsRow(list, 'Domains1 renewal failed')
})

test('a service whose only address is local keeps its Domains row: "This computer only"', async () => {
  // No custom domain, a `localho.st` address: the row is there, says what
  // the app has, and opens the page where a domain is added.
  const api = mockUse({
    domains: [],
    reach: { state: 'local_only', reachable: 0, total: 1 },
  })
  const { list } = renderRows('deployments')
  const row = await domainsRow(list, 'DomainsThis computer only')
  expect(row.getAttribute('href')).toBe('/projects/synthetic-api/domains')
  // In words, not a dot a colour would have to explain, and not as trouble.
  const said = [...row.querySelectorAll('span')].find(
    (span) => span.textContent === 'This computer only'
  )
  expect(said?.className).not.toContain('sr-only')
  expect(said?.className).not.toContain('text-red')
  expect(api.called('GET', '/projects/7/custom-domains')).toBe(true)
})

test('with no custom domain and nothing judged yet, the Domains row is still there, and marks its page', async () => {
  const api = mockUse({ domains: [] })
  const { list } = renderRows('domains')
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/custom-domains')).toBe(true)
  )
  // Never hidden for missing configuration; it claims nothing it was not told.
  const row = await domainsRow(list, 'Domains')
  expect(row.getAttribute('aria-current')).toBe('page')
  expect(
    [...list.querySelectorAll('[aria-current]')].map((a) => a.textContent)
  ).toEqual(['Domains'])
})

test('an app hosted elsewhere has no addresses here, so no Domains row', async () => {
  const api = mockUse({})
  const { list } = renderRows('project', 'external')
  await waitFor(() => expect(titles(list).length).toBeGreaterThan(0))
  expect(titles(list)).not.toContain('Domains')
  expect(api.called('GET', '/monitors-health/projects')).toBe(false)
})

test('the quick tour points at the views, so each is a row while it runs', async () => {
  const api = mockUse({ analytics: false })
  setProjectTourActive(true)
  const { list } = renderRows('project')
  // Still a row once its answer says it holds nothing.
  await waitFor(() =>
    expect(api.called('GET', '/projects/7/has-events')).toBe(true)
  )
  expect(list.querySelector('[data-tour="analytics"]')?.textContent).toBe(
    'Analytics'
  )
})

test('folded to icons, the sidebar still lists the views, named by label', async () => {
  const api = mockApi({
    'GET /projects/by-slug/synthetic-api': () =>
      jsonResponse({ id: 7, slug: 'synthetic-api', source_type: 'git' }),
  })
  const view = render(
    <QueryClientProvider
      client={
        new QueryClient({ defaultOptions: { queries: { retry: false } } })
      }
    >
      <MemoryRouter initialEntries={['/projects/synthetic-api/runtime']}>
        <SidebarProvider>
          <CompactServiceViews slug="synthetic-api" />
        </SidebarProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  const logs = await view.findByRole('link', { name: 'Logs' })
  expect(logs.getAttribute('href')).toBe('/projects/synthetic-api/runtime')
  expect(logs.getAttribute('aria-current')).toBe('page')
  expect(view.getByRole('link', { name: 'Settings' })).toBeTruthy()
  expect(api.calls.length).toBeGreaterThan(0)
})

test('a view of an area switched off is under Add, whatever it holds', async () => {
  writeConsoleAreas(SIMPLE)
  try {
    // The service does receive page views: Analytics would be a row.
    mockUse({ analytics: true })
    const { view, list } = renderRows('deployments')
    await waitFor(() =>
      expect(titles(list)).toEqual([
        'Overview',
        'Deployments',
        'Logs',
        'Variables',
        'Settings',
        'Domains',
      ])
    )
    fireEvent.pointerDown(view.getByRole('button', { name: 'Add a view' }), {
      button: 0,
      ctrlKey: false,
    })
    const menu = await view.findByRole('menu')
    expect(menu.textContent).toContain('Switched off')
    expect(menu.textContent).not.toContain('Not set up yet')
    expect(
      [...menu.querySelectorAll('[data-area-off]')].map((item) =>
        item.getAttribute('data-area-off')
      )
    ).toEqual(['errors', 'analytics'])
    // Choosing one lists the area again, for every service.
    fireEvent.click(menu.querySelector('[data-area-off="errors"]') as Element)
    await waitFor(() => expect(titles(list)).toContain('Errors'))
    expect(isAreaOn(readConsoleAreas(), 'errors')).toBe(true)
    expect(titles(list)).not.toContain('Analytics')
  } finally {
    localStorage.clear()
  }
})

test('the view shown keeps its row while its area is switched off', async () => {
  writeConsoleAreas(SIMPLE)
  try {
    mockUse({})
    const { list } = renderRows('errors')
    await waitFor(() => expect(titles(list)).toContain('Errors'))
    expect(isAreaOn(readConsoleAreas(), 'errors')).toBe(false)
  } finally {
    localStorage.clear()
  }
})
