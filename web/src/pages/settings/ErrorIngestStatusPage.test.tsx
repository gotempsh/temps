// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, describe, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ErrorIngestStatus } from '@/api/client'
import { client } from '@/api/client/client.gen'
import { restoreApiClient } from '@/test/api-client'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { ErrorIngestStatusPage } from './ErrorIngestStatusPage'

installBrowserWindow()
const originalConfig = client.getConfig()
afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

const MiB = 1024 * 1024

const status = (
  overrides: Partial<ErrorIngestStatus> = {}
): ErrorIngestStatus => ({
  accepted_events: 1204,
  accepted_records: 1300,
  database_available: true,
  dead_letter_dropped: 0,
  dead_lettered: 0,
  digested_segments: 4,
  disk_low: false,
  duplicate_events: 7,
  inflight_bytes: 0,
  rejected_disk_low: 0,
  rejected_saturated: 0,
  rejected_spool_full: 0,
  rejected_write_failed: 0,
  replayed_segments: 0,
  retried_events: 2,
  spool_bytes: 12 * MiB,
  spool_max_bytes: 256 * MiB,
  torn_bytes: 0,
  written_events: 1190,
  forwarding: {
    budget_bytes: 0,
    dropped: 0,
    dsns: 0,
    failed: 0,
    forwarded: 0,
    inflight_bytes: 0,
  },
  parse_budget_bytes: 0,
  parse_budget_refused_requests: 0,
  rate_limited_requests: 0,
  started_at: '2026-12-01T10:00:00Z',
  unknown_key_refused_requests: 0,
  ...overrides,
})

const emptyForwarding = {
  data: [],
  page: 1,
  page_size: 20,
  total_count: 0,
  totals: {
    budget_bytes: 0,
    dropped: 0,
    dsns: 0,
    failed: 0,
    forwarded: 0,
    inflight_bytes: 0,
  },
}

function serve(
  answer: () => Response,
  forwarding: () => Response = () => json(emptyForwarding)
) {
  client.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async (input: RequestInfo | URL) => {
        const request = input instanceof Request ? input : new Request(input)
        const path = new URL(request.url).pathname
        if (path.endsWith('/ingest-status')) return answer()
        if (path.endsWith('/forwarding-status')) return forwarding()
        // Settings and anything else stay pending: the page does not need them.
        return new Promise<Response>(() => {})
      },
      { preconnect: fetch.preconnect }
    ),
  })
}

const json = (body: unknown, code = 200) =>
  new Response(JSON.stringify(body), {
    status: code,
    headers: { 'content-type': 'application/json' },
  })

function renderPage(
  queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
) {
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter>
        <BreadcrumbProvider>
          <ErrorIngestStatusPage />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

describe('Error ingest status', () => {
  test('shows the verdict, the backlog and the counters', async () => {
    serve(() => json(status()))
    const view = renderPage()
    expect(await view.findByText('Accepting events')).toBeTruthy()
    expect(
      view.getByText('12.0 MiB of 256 MiB waiting to be stored')
    ).toBeTruthy()
    expect(view.getByText('1,204')).toBeTruthy()
    expect(
      view.getByText('Nothing refused since the server started.')
    ).toBeTruthy()
    expect(
      await view.findByText('No DSN forwards to another tracker')
    ).toBeTruthy()
  })

  test('lists what was refused or lost, amber when events were dead-lettered', async () => {
    serve(() => json(status({ dead_lettered: 3, rate_limited_requests: 40 })))
    const view = renderPage()
    expect(await view.findByText('Dead-lettered')).toBeTruthy()
    expect(view.getByText('Rate limited (429)')).toBeTruthy()
    const section = view
      .getByRole('heading', { name: 'Refused and lost' })
      .closest('section')
    expect(section?.className).toContain('border-amber-400')
    expect(section?.className).toContain('bg-amber-50')
  })

  test('lists every forwarding DSN, each opening its service setting', async () => {
    serve(
      () => json(status()),
      () =>
        json({
          ...emptyForwarding,
          total_count: 1,
          totals: {
            ...emptyForwarding.totals,
            dsns: 1,
            forwarded: 40,
            failed: 2,
          },
          data: [
            {
              dsn_id: 9,
              dsn_name: 'Production',
              project_id: 3,
              project_name: 'Shop',
              project_slug: 'shop',
              target_host: 'errors.example.test',
              forwarded: 40,
              failed: 2,
              dropped: 0,
              last_error: 'HTTP 403',
              last_error_at: '2026-12-06T10:00:00Z',
              last_success_at: '2026-12-06T09:00:00Z',
              stats_since: '2026-12-06T08:00:00Z',
            },
          ],
        })
    )
    const view = renderPage()
    const link = await view.findByRole('link', { name: /Shop/ })
    expect(link.getAttribute('href')).toBe(
      '/projects/shop/errors/automation#setting-error-forwarding'
    )
    expect(view.getByText('Failing')).toBeTruthy()
    expect(view.getByText('Last error: HTTP 403')).toBeTruthy()
    expect(
      view.getByText(
        /40 forwarded · 2 failed · 0 dropped since the server started/
      )
    ).toBeTruthy()
  })

  test('a failed forwarding refresh keeps the rows and says they are stale', async () => {
    let failing = false
    serve(
      () => json(status()),
      () =>
        failing
          ? json({ title: 'Database unavailable' }, 500)
          : json({
              ...emptyForwarding,
              total_count: 1,
              totals: { ...emptyForwarding.totals, dsns: 1, forwarded: 3 },
              data: [
                {
                  dsn_id: 9,
                  dsn_name: 'Production',
                  project_id: 3,
                  project_name: 'Shop',
                  project_slug: 'shop',
                  target_host: 'errors.example.test',
                  forwarded: 3,
                  failed: 0,
                  dropped: 0,
                  stats_since: '2026-12-06T08:00:00Z',
                },
              ],
            })
    )
    const queryClient = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = renderPage(queryClient)
    expect(await view.findByRole('link', { name: /Shop/ })).toBeTruthy()
    failing = true
    // Only the forwarding list: the settings read never answers here.
    await queryClient.refetchQueries({
      predicate: (query) =>
        JSON.stringify(query.queryKey).includes('listForwardingStatus'),
    })
    expect(await view.findByText(/Forwarding status unavailable/)).toBeTruthy()
    expect(view.getByRole('link', { name: /Shop/ })).toBeTruthy()
  })

  test('a refused read says access denied, with nothing to retry', async () => {
    serve(() =>
      json(
        {
          type: 'about:blank',
          title: 'Forbidden',
          status: 403,
          detail: 'Missing permission SystemRead',
        },
        403
      )
    )
    const view = renderPage()
    expect(
      await view.findByText('Error ingest status: access denied')
    ).toBeTruthy()
    expect(view.queryByRole('button', { name: 'Retry' })).toBeNull()
  })

  test('a failed read offers Retry', async () => {
    serve(() => json({ title: 'Internal', status: 500 }, 500))
    const view = renderPage()
    expect(
      await view.findByText('Error ingest status unavailable')
    ).toBeTruthy()
    expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  })
})
