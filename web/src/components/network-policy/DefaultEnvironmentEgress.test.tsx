// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  act,
  cleanup,
  fireEvent,
  render,
  waitFor,
} from '@testing-library/react'
import { Toaster, toast } from 'sonner'
import type { NetworkPolicySettings } from '@/lib/network-policy'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import {
  DefaultEnvironmentEgress,
  restrictedDefaultNotEnforcedReason,
} from './DefaultEnvironmentEgress'

installBrowserWindow()
afterEach(() => {
  cleanup()
  toast.dismiss()
})

const READ = 'GET /network-policy/settings'
const WRITE = 'PATCH /network-policy/settings'
const REASON =
  '1 of 2 nodes is not in Enforce mode: worker-1 (off). A workload placed there is not restricted.'

function settings(
  overrides: Partial<NetworkPolicySettings> = {}
): NetworkPolicySettings {
  return {
    default_environment_egress: 'open',
    updated_at: '2026-01-01T00:00:00Z',
    updated_by: null,
    enforcement: {
      configured: false,
      placed: false,
      reason: REASON,
      setup_path: '/settings/network-policy',
      applying: false,
      nodes: [],
      nodes_withheld: false,
    },
    ...overrides,
  }
}

function renderSection(canEdit: boolean) {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <QueryClientProvider client={client}>
      <DefaultEnvironmentEgress canEdit={canEdit} />
      <Toaster />
    </QueryClientProvider>
  )
}

function pressed(view: ReturnType<typeof render>, name: RegExp) {
  return view.getByRole('button', { name }).getAttribute('aria-pressed')
}

test('the stored default is the selected option, and open warns about nothing', async () => {
  const api = mockApi({ [READ]: () => jsonResponse(settings()) })
  const view = renderSection(true)

  await waitFor(() => expect(pressed(view, /^Open/)).toBe('true'))
  expect(pressed(view, /^Restricted/)).toBe('false')
  expect(view.queryByText('Not enforced on every node')).toBeNull()
  api.restore()
})

test('an admin makes restricted the default and is told where it will not hold', async () => {
  let sent: unknown
  // What the server stores: the change is read back after it is saved.
  let stored = settings()
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: async (request) => {
      sent = await request.json()
      stored = settings({
        default_environment_egress: 'restricted',
        updated_by: 1,
      })
      return jsonResponse(stored)
    },
  })
  const view = renderSection(true)
  await waitFor(() => expect(pressed(view, /^Open/)).toBe('true'))

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  await waitFor(() => expect(pressed(view, /^Restricted/)).toBe('true'))
  expect(sent).toEqual({ default_environment_egress: 'restricted' })
  expect(view.getByText('Not enforced on every node')).toBeTruthy()
  expect(view.getAllByText(REASON).length).toBeGreaterThan(0)
  expect(
    await view.findByText(
      'New environments start restricted, not enforced everywhere'
    )
  ).toBeTruthy()
  api.restore()
})

test('a saved default whose enforcement could not be read says so, then shows the re-read report', async () => {
  let stored = settings()
  const api = mockApi({
    [READ]: () => jsonResponse(stored),
    [WRITE]: () => {
      stored = settings({
        default_environment_egress: 'restricted',
        updated_by: 1,
      })
      return jsonResponse({ ...stored, enforcement: null })
    },
  })
  const view = renderSection(true)
  await waitFor(() => expect(pressed(view, /^Open/)).toBe('true'))

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  await waitFor(() => expect(pressed(view, /^Restricted/)).toBe('true'))
  expect(
    await view.findByText(/whether every node enforces it could not be checked/)
  ).toBeTruthy()
  // The re-read brings a current report, naming the node that does not
  // enforce.
  await waitFor(() =>
    expect(view.getAllByText(REASON).length).toBeGreaterThan(0)
  )
  api.restore()
})

test('a failed re-read after a save keeps the saved default on screen', async () => {
  let reads = 0
  const api = mockApi({
    [READ]: () => {
      reads += 1
      return reads === 1
        ? jsonResponse(settings())
        : jsonResponse({ title: 'Unavailable', status: 503 }, 503)
    },
    [WRITE]: () =>
      jsonResponse(
        settings({ default_environment_egress: 'restricted', updated_by: 1 })
      ),
  })
  const view = renderSection(true)
  await waitFor(() => expect(pressed(view, /^Open/)).toBe('true'))

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  await waitFor(() => expect(reads).toBeGreaterThan(1))
  await waitFor(() => expect(pressed(view, /^Restricted/)).toBe('true'))
  // The failure is said, next to the value, not instead of it.
  expect(
    await view.findByText(/Network policy settings unavailable/)
  ).toBeTruthy()
  expect(view.getByRole('button', { name: /^Open/ })).toBeTruthy()
  expect(pressed(view, /^Restricted/)).toBe('true')
  api.restore()
})

test('a refused change is reported and the default stays as it was', async () => {
  const api = mockApi({
    [READ]: () => jsonResponse(settings()),
    [WRITE]: () =>
      jsonResponse(
        {
          title: 'Invalid Network Policy',
          status: 400,
          detail: "default_environment_egress must be 'open' or 'restricted'",
        },
        400
      ),
  })
  const view = renderSection(true)
  await waitFor(() => expect(pressed(view, /^Open/)).toBe('true'))

  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: /^Restricted/ }))
  })

  expect(await view.findByText('Could not change the default')).toBeTruthy()
  expect(
    await view.findByText(
      "default_environment_egress must be 'open' or 'restricted'"
    )
  ).toBeTruthy()
  expect(pressed(view, /^Open/)).toBe('true')
  api.restore()
})

test('without edit rights the default is shown and cannot be changed', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(settings({ default_environment_egress: 'restricted' })),
  })
  const view = renderSection(false)

  await waitFor(() => expect(pressed(view, /^Restricted/)).toBe('true'))
  expect(
    view.getByText('Read-only: only instance admins can change the default.')
  ).toBeTruthy()
  const open = view.getByRole('button', { name: /^Open/ }) as HTMLButtonElement
  expect(open.disabled).toBe(true)
  await act(async () => {
    fireEvent.click(open)
  })
  expect(api.called('PATCH', '/network-policy/settings')).toBe(false)
  api.restore()
})

test('a restricted default that every node enforces has no warning', () => {
  expect(
    restrictedDefaultNotEnforcedReason({
      default_environment_egress: 'restricted',
      enforcement: {
        configured: true,
        placed: false,
        applying: false,
        nodes: [],
        nodes_withheld: false,
      },
    })
  ).toBeNull()
  expect(
    restrictedDefaultNotEnforcedReason({
      default_environment_egress: 'restricted',
      enforcement: {
        configured: false,
        placed: false,
        applying: false,
        nodes: [],
        nodes_withheld: false,
      },
    })
  ).toContain('Not every node is in Enforce mode')
})

test('a restricted default that nodes are still applying is not called unenforced', async () => {
  const api = mockApi({
    [READ]: () =>
      jsonResponse(
        settings({
          default_environment_egress: 'restricted',
          enforcement: {
            configured: false,
            placed: false,
            applying: true,
            reason: 'worker-1 has not confirmed applying the latest rules yet.',
            setup_path: '/settings/network-policy',
            nodes: [],
            nodes_withheld: false,
          },
        })
      ),
  })
  const view = renderSection(true)
  expect(
    await view.findByText('Nodes are applying the latest policy')
  ).toBeTruthy()
  expect(view.getByText(/worker-1 has not confirmed/)).toBeTruthy()
  expect(view.queryByText('Not enforced on every node')).toBeNull()
  api.restore()
})
