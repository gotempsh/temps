// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { PostgresWalHealth } from '@/api/client/types.gen'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { WalArchivingStatus } from './WalArchivingStatus'

installBrowserWindow()
afterEach(cleanup)

const snapshot: PostgresWalHealth = {
  probed_at: '2026-01-01T02:00:00Z',
  archive_mode: 'on',
  archive_command: 'wal-g wal-push %p',
  archive_backlog: 0,
  pg_wal_bytes: 64 * 1024 * 1024,
  max_wal_size_bytes: 1024 * 1024 * 1024,
  oldest_wal_age_secs: 0,
  stale_slots: [],
  warnings: [],
}

// The alarm is raised for any project the database is linked to. The links
// this user may list, and one page of them, are all covered here; the server,
// which knows every link, says one is not. The panel must warn.
test('the warning comes from the server answer for every linked project, not from the links listed', async () => {
  const api = mockApi({
    'GET /external-services/7/wal-archive/alarm-coverage': () =>
      jsonResponse({
        configured: false,
        uncertain: true,
        linked: true,
        raised: true,
        reason:
          'No enabled notification route sends critical metric alerts to an enabled provider for some of the projects this database is linked to',
        setup_path: '/settings/notifications?tab=routes',
      }),
    'GET /external-services/7/projects': () =>
      jsonResponse([{ id: 1, project: { id: 2, slug: 'shop' } }]),
    'GET /notification-routes/coverage': () =>
      jsonResponse({
        configured: true,
        severity: 'critical',
        provider_ids: [1],
        route_ids: [1],
        cloud_delivery: false,
      }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/storage/7']}>
        <WalArchivingStatus serviceId={7} snapshot={snapshot} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  expect(
    await view.findByText('Archiving alarms may not notify anyone')
  ).not.toBeNull()
  expect(
    api.called('GET', '/external-services/7/wal-archive/alarm-coverage')
  ).toBe(true)
  api.restore()
})

// A database page revisited after its coverage was read once: the cached
// answer says someone is notified, and the new read fails. The panel must
// say that it could not check, not stay silent on the earlier answer.
test('a coverage read that fails after an earlier one succeeded shows the warning', async () => {
  let fail = false
  const api = mockApi({
    'GET /external-services/7/wal-archive/alarm-coverage': () =>
      fail
        ? jsonResponse({ title: 'Failed to check alarm coverage' }, 500)
        : jsonResponse({
            configured: true,
            uncertain: false,
            linked: true,
            raised: true,
            reason: null,
            setup_path: null,
          }),
  })
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  const view = render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/storage/7']}>
        <WalArchivingStatus serviceId={7} snapshot={snapshot} />
      </MemoryRouter>
    </QueryClientProvider>
  )
  await waitFor(() =>
    expect(
      api.called('GET', '/external-services/7/wal-archive/alarm-coverage')
    ).toBe(true)
  )
  await waitFor(() => expect(client.isFetching()).toBe(0))
  expect(view.queryByText('Archiving alarms may not notify anyone')).toBeNull()

  fail = true
  await client.refetchQueries()
  expect(
    await view.findByText('Archiving alarms may not notify anyone')
  ).not.toBeNull()
  expect(
    view.queryByText(/Could not check where archiving alarms are delivered/)
  ).not.toBeNull()
  api.restore()
})
