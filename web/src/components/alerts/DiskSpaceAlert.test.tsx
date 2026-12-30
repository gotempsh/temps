// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, cleanup, fireEvent, render } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import { getDiskStatusQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { DiskSpaceAlert } from './DiskSpaceAlert'

afterEach(() => {
  cleanup()
  localStorage.clear()
})

const DISMISSED_KEY = 'temps-disk-space-alert-dismissed'

interface Alert {
  mount: string
  percent: number
}

function status(alerts: Alert[], enabled = true) {
  return {
    enabled,
    threshold_percent: 80,
    checked_at: '2026-01-01T00:00:00Z',
    disks: [],
    alerts: alerts.map((alert) => ({
      mount_point: alert.mount,
      usage_percent: alert.percent,
      available_human: '10.00 GB',
    })),
  }
}

/** The banner as an administrator sees it; `set` replaces what the disks report. */
function mount(alerts: Alert[], enabled = true) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getDiskStatusQueryKey(), status(alerts, enabled))
  const view = render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider value={{ user: { role: 'admin' } } as never}>
        <MemoryRouter>
          <DiskSpaceAlert />
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
  // The query cache tells its observers on the next tick, not synchronously.
  const set = (next: Alert[]) =>
    act(async () => {
      client.setQueryData(getDiskStatusQueryKey(), status(next))
      await new Promise((resolve) => setTimeout(resolve, 0))
    })
  return { view, set }
}

const shown = (view: ReturnType<typeof mount>['view']) =>
  view.queryByText(/Disk space (running|critically) low/)

const dismiss = (view: ReturnType<typeof mount>['view']) =>
  fireEvent.click(
    view.getByRole('button', { name: 'Dismiss disk space warning' })
  )

test('warns about the fullest disk over the threshold and links to its settings', () => {
  const { view } = mount([
    { mount: '/data', percent: 83.3 },
    { mount: '/var', percent: 81 },
  ])
  expect(shown(view)?.textContent).toBe('Disk space running low')
  expect(view.container.textContent).toContain('/data')
  expect(view.container.textContent).toContain('83.3% full')
  expect(view.container.textContent).toContain('(2 disks over threshold)')
  expect(
    view.getByRole('link', { name: 'Disk settings' }).getAttribute('href')
  ).toBe('/settings/disk-monitoring')
})

test('shows nothing while no disk is over the threshold or monitoring is off', () => {
  expect(shown(mount([]).view)).toBeNull()
  cleanup()
  expect(shown(mount([{ mount: '/data', percent: 95 }], false).view)).toBeNull()
})

test('stays dismissed on the next page load', () => {
  const first = mount([{ mount: '/data', percent: 83.3 }])
  dismiss(first.view)
  expect(shown(first.view)).toBeNull()
  first.view.unmount()

  // A reload or a new sign-in: the same warning does not return.
  const second = mount([{ mount: '/data', percent: 84.1 }])
  expect(shown(second.view)).toBeNull()
})

test('returns when the dismissed disk reaches critical, and that can be dismissed too', async () => {
  const { view, set } = mount([{ mount: '/data', percent: 83.3 }])
  dismiss(view)
  await set([{ mount: '/data', percent: 91 }])
  expect(shown(view)?.textContent).toBe('Disk space critically low')

  dismiss(view)
  expect(shown(view)).toBeNull()
  // Falling back under critical is not news: it was dismissed at worse.
  await set([{ mount: '/data', percent: 85 }])
  expect(shown(view)).toBeNull()
  await set([{ mount: '/data', percent: 96 }])
  expect(shown(view)).toBeNull()
})

test('returns when another disk becomes the fullest', async () => {
  const { view, set } = mount([{ mount: '/data', percent: 83.3 }])
  dismiss(view)
  await set([
    { mount: '/data', percent: 83.3 },
    { mount: '/var', percent: 88 },
  ])
  expect(view.container.textContent).toContain('/var')
})

test('returns for a new episode after the disk recovered', async () => {
  const { view, set } = mount([{ mount: '/data', percent: 83.3 }])
  dismiss(view)
  expect(localStorage.getItem(DISMISSED_KEY)).not.toBeNull()

  await set([])
  expect(localStorage.getItem(DISMISSED_KEY)).toBeNull()
  await set([{ mount: '/data', percent: 82 }])
  expect(shown(view)?.textContent).toBe('Disk space running low')
})

test('ignores a stored dismissal it cannot read', () => {
  localStorage.setItem(DISMISSED_KEY, 'not json')
  expect(shown(mount([{ mount: '/data', percent: 83.3 }]).view)).not.toBeNull()
  cleanup()
  localStorage.setItem(DISMISSED_KEY, JSON.stringify({ mount: 7 }))
  expect(shown(mount([{ mount: '/data', percent: 83.3 }]).view)).not.toBeNull()
})

test('returns for a new episode of a disk that recovered while another kept alerting', async () => {
  const { view, set } = mount([
    { mount: '/data', percent: 95 },
    { mount: '/backup', percent: 85 },
  ])
  dismiss(view)
  expect(shown(view)).toBeNull()
  // /data recovers; /backup is still over the threshold and is announced.
  await set([{ mount: '/backup', percent: 85 }])
  expect(view.getByText('/backup')).toBeTruthy()
  expect(localStorage.getItem(DISMISSED_KEY)).toBeNull()
  // /data fills up again: a new episode, not the one that was dismissed.
  await set([
    { mount: '/data', percent: 95 },
    { mount: '/backup', percent: 85 },
  ])
  expect(shown(view)?.textContent).toBe('Disk space critically low')
  expect(view.getByText('/data')).toBeTruthy()
})

test('a dismissed disk stays dismissed while it is still over the threshold beside another', async () => {
  const { view, set } = mount([
    { mount: '/data', percent: 95 },
    { mount: '/backup', percent: 85 },
  ])
  dismiss(view)
  await set([
    { mount: '/data', percent: 96 },
    { mount: '/backup', percent: 86 },
  ])
  expect(shown(view)).toBeNull()
  expect(JSON.parse(localStorage.getItem(DISMISSED_KEY) ?? 'null')).toEqual({
    mount: '/data',
    severity: 'critical',
  })
})
