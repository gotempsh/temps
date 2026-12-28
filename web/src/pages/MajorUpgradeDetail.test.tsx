// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { shouldRetryQuery } from '@/lib/query-retry'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { MajorUpgradeDetail } from './MajorUpgradeDetail'

installBrowserWindow()

afterEach(cleanup)

const UPGRADE = '/external-services/3/upgrades'

function respondWith(upgradeId: number, status: number, body: unknown) {
  return mockApi({
    [`GET ${UPGRADE}/${upgradeId}`]: () => jsonResponse(body, status),
    [`GET ${UPGRADE}/${upgradeId}/logs`]: () => jsonResponse(body, status),
  })
}

function renderAt(
  path: string,
  retry: typeof shouldRetryQuery | false = shouldRetryQuery
) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry } },
  })
  return render(
    <QueryClientProvider client={client}>
      <BreadcrumbProvider>
        <MemoryRouter initialEntries={[path]}>
          <Routes>
            <Route
              path="/storage/:id/upgrades/:upgradeId"
              element={<MajorUpgradeDetail />}
            />
          </Routes>
        </MemoryRouter>
      </BreadcrumbProvider>
    </QueryClientProvider>
  )
}

test('an unknown upgrade id shows a not-found state instead of loading forever', async () => {
  respondWith(77, 404, { title: 'Not Found', detail: 'Upgrade 77 not found' })
  const view = renderAt('/storage/3/upgrades/77')
  expect(await view.findByText('Upgrade not found')).toBeTruthy()
  expect(
    view.getByText(/Upgrade #77 does not exist for service 3/)
  ).toBeTruthy()
})

test('a non-numeric id is reported as invalid without any request', async () => {
  const api = respondWith(77, 200, {})
  const view = renderAt('/storage/3/upgrades/abc')
  expect(await view.findByText('Invalid upgrade')).toBeTruthy()
  expect(api.calls).toHaveLength(0)
})

test('Retry also re-reads the logs when both reads failed and the upgrade has since finished', async () => {
  let healthy = false
  const answer = (body: unknown) => () =>
    healthy
      ? jsonResponse(body)
      : jsonResponse({ title: 'Service Unavailable' }, 503)
  mockApi({
    [`GET ${UPGRADE}/5/logs`]: answer({ content: 'migration finished ok' }),
    [`GET ${UPGRADE}/5`]: answer({
      id: 5,
      service_id: 3,
      from_version: '16',
      to_version: '17',
      from_image: 'postgres:16',
      to_image: 'postgres:17',
      status: 'completed',
      phase: 'done',
      log_id: 'log-5',
      pre_upgrade_backup_id: null,
      rollback_volume_name: null,
      error_message: null,
      attempt: 1,
      started_at: '2026-10-12T00:00:00Z',
      finished_at: '2026-10-12T00:05:00Z',
      created_at: '2026-10-12T00:00:00Z',
    }),
  })
  const view = renderAt('/storage/3/upgrades/5', false)
  const retry = await view.findByRole('button', { name: 'Retry' })
  healthy = true
  await act(async () => {
    fireEvent.click(retry)
  })
  expect(await view.findByText('migration finished ok')).toBeTruthy()
})

function failedUpgradeOf(
  topology: string,
  readService?: () => Promise<Response>
) {
  const upgrade = {
    id: 5,
    service_id: 3,
    from_version: '17',
    to_version: '18',
    from_image: 'postgres:17',
    to_image: 'postgres:18',
    status: 'failed',
    phase: 'snapshot',
    log_id: 'log-5',
    pre_upgrade_backup_id: null,
    rollback_volume_name: null,
    error_message: null,
    attempt: 1,
    started_at: '2026-10-12T00:00:00Z',
    finished_at: '2026-10-12T00:05:00Z',
    created_at: '2026-10-12T00:00:00Z',
  }
  mockApi({
    [`GET ${UPGRADE}/5/logs`]: () => jsonResponse({ content: 'stopped here' }),
    [`GET ${UPGRADE}/5`]: () => jsonResponse(upgrade),
    'GET /external-services/3':
      readService ??
      (() =>
        jsonResponse({
          sensitive_parameters: [],
          current_parameters: {},
          service: {
            id: 3,
            name: 'orders-db',
            service_type: 'postgres',
            status: 'running',
            topology,
            created_at: '2026-01-01T00:00:00Z',
            updated_at: '2026-01-01T00:00:00Z',
          },
        })),
  })
}

test('a failed upgrade of a cluster says why it cannot be retried', async () => {
  failedUpgradeOf('cluster')
  const view = renderAt('/storage/3/upgrades/5')
  expect(await view.findByText(/Not available for clusters/)).toBeTruthy()
  expect(view.getByText(/may have turned on WAL archiving/)).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Retry' })).toBeNull()
})

test('Retry waits until it is known whether the service is a cluster', async () => {
  let answer: (response: Response) => void = () => {}
  failedUpgradeOf('cluster', () => new Promise((resolve) => (answer = resolve)))
  const view = renderAt('/storage/3/upgrades/5')
  expect(await view.findByText('stopped here')).toBeTruthy()
  expect(view.queryByRole('button', { name: 'Retry' })).toBeNull()

  // A service that cannot be read leaves the answer to the server.
  answer(jsonResponse({ title: 'Forbidden' }, 403))
  expect(await view.findByRole('button', { name: 'Retry' })).toBeTruthy()
})

test('a failed upgrade of a standalone service can still be retried', async () => {
  failedUpgradeOf('standalone')
  const view = renderAt('/storage/3/upgrades/5')
  expect(await view.findByText('stopped here')).toBeTruthy()
  expect(view.getByRole('button', { name: 'Retry' })).toBeTruthy()
  expect(view.queryByText(/Not available for clusters/)).toBeNull()
})
