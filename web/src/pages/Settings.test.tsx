// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client'
import { getControlPlaneReachQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type { PlatformSettings } from '@/api/platformSettings'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import {
  CONSOLE_MAX_SCROLL,
  ConsoleShell,
  NEAR_THE_END,
  expectOnlyConsoleScrolled,
} from '@/test/console-shell'
import { installBrowserWindow } from '@/test/dom'
import { installFakeScrollLayout } from '@/test/fake-scroll-layout'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { Settings } from './Settings'

installBrowserWindow()
const layout = installFakeScrollLayout()
afterEach(cleanup)

const SETTINGS = {
  external_url: 'https://console.example.com',
  preview_domain: 'localho.st',
  letsencrypt: { email: 'dev@example.com', environment: 'production' },
} as PlatformSettings

function renderSettings(
  entry: string,
  routes: Parameters<typeof mockApi>[0] = {},
  client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
) {
  mockApi(routes)
  seed(client)
  return renderWith(client, entry)
}

function seed(client: QueryClient) {
  client.setQueryData(['platform-settings'], SETTINGS)
  client.setQueryData(getControlPlaneReachQueryKey(), {
    api_url: 'https://console.example.com/api',
    state: 'unknown',
    reason:
      'Not checked: no deployed container is running on this machine to try console.example.com:443 from.',
  })
}

function renderWith(client: QueryClient, entry: string) {
  const user = { id: 1, role: 'admin' } as unknown as UserResponse
  return render(
    <QueryClientProvider client={client}>
      <AuthContext.Provider
        value={{
          user,
          isLoading: false,
          error: null,
          logout: async () => {},
          refetch: () => {},
        }}
      >
        <MemoryRouter initialEntries={[entry]}>
          <BreadcrumbProvider>
            <ConsoleShell>
              <Settings />
            </ConsoleShell>
          </BreadcrumbProvider>
        </MemoryRouter>
      </AuthContext.Provider>
    </QueryClientProvider>
  )
}

test('a #public-ingress link centres the field in the page and leaves the shell in place', async () => {
  // On a short screen the field sits at the end of what the page can scroll.
  layout.place('#public-ingress', NEAR_THE_END)
  const view = renderSettings('/settings#public-ingress')
  await waitFor(() =>
    expect(view.container.querySelector('#public-ingress')).not.toBeNull()
  )
  await waitFor(() => expect(layout.scrolls.length).toBeGreaterThan(0))
  expectOnlyConsoleScrolled(layout, CONSOLE_MAX_SCROLL)
})

test('without the hash the settings page does not scroll', async () => {
  layout.place('#public-ingress', NEAR_THE_END)
  const view = renderSettings('/settings')
  await waitFor(() =>
    expect(view.container.querySelector('#public-ingress')).not.toBeNull()
  )
  expect(layout.scrolls).toEqual([])
  expect(layout.intoView).toEqual([])
})

test('a stored public ingress URL inside the preview domain is reported under the field', async () => {
  const conflict =
    "Public ingress URL host 'ingress.preview.example.test' is inside the preview domain 'preview.example.test'."
  const view = renderSettings('/settings', {
    'GET /settings/public-ingress': () =>
      jsonResponse({
        effective_url: 'https://ingress.preview.example.test',
        source: 'explicit',
        configured: true,
        reason: null,
        preview_domain_conflict: conflict,
        setup_path: '/settings#public-ingress',
      }),
  })
  await waitFor(() => {
    const field = view.container.querySelector('#public-ingress')
    expect(field?.textContent).toContain(
      'Public ingress URL is inside the preview domain'
    )
    expect(field?.textContent).toContain(conflict)
  })
  // Callbacks still arrive, so the reachability warning stays away.
  expect(
    view.container.querySelector('#public-ingress')?.textContent
  ).not.toContain('Third parties cannot reach this URL')
})

test('the external URL field says what deployed apps use it for and can be linked to', async () => {
  const view = renderSettings('/settings#external-url')
  await waitFor(() =>
    expect(view.container.querySelector('#external-url')).not.toBeNull()
  )
  const field = view.container.querySelector('#external-url')
  expect(field?.textContent).toContain('https://console.example.com/api')
  expect(field?.textContent).toContain(
    'Not checked: no deployed container is running'
  )
})

test('saving the external URL asks again whether deployed apps reach Temps', async () => {
  const saved = { ...SETTINGS, external_url: 'https://temps.example.com' }
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  seed(client)
  let stored = SETTINGS
  const api = mockApi({
    'GET /settings': () => jsonResponse(stored),
    'PUT /settings': () => {
      stored = saved
      return jsonResponse(saved)
    },
    // What the server reports follows what is stored.
    'GET /system/control-plane-reach': () =>
      jsonResponse({
        api_url: `${stored.external_url}/api`,
        state: 'unknown',
        reason: 'Not checked yet.',
      }),
  })
  const view = renderWith(client, '/settings')
  const input = await waitFor(() => {
    const found = view.container.querySelector<HTMLInputElement>(
      '#external-url input'
    )
    expect(found).not.toBeNull()
    return found as HTMLInputElement
  })
  fireEvent.input(input, { target: { value: 'https://temps.example.com' } })
  fireEvent.submit(view.container.querySelector('form') as HTMLFormElement)

  // The line under the field is read again instead of showing the old address.
  await waitFor(
    () =>
      expect(
        view.container.querySelector('#external-url')?.textContent
      ).toContain('https://temps.example.com/api'),
    { timeout: 5000 }
  )
  expect(api.called('PUT', '/settings')).toBe(true)
})

test('the certificate key is shown as stored and survives saving another setting', async () => {
  const stored = {
    ...SETTINGS,
    letsencrypt: { ...SETTINGS.letsencrypt, key_algorithm: 'ecdsa-p256' },
  } as PlatformSettings
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  seed(client)
  client.setQueryData(['platform-settings'], stored)
  let sent: unknown
  mockApi({
    'GET /settings': () => jsonResponse(stored),
    'PUT /settings': async (request) => {
      sent = await request.json()
      return jsonResponse(stored)
    },
  })
  const view = renderWith(client, '/settings')
  await waitFor(() =>
    expect(
      view.container.querySelector('#letsencrypt-key-algorithm')?.textContent
    ).toContain('P-256')
  )
  fireEvent.input(
    view.container.querySelector('#letsencrypt-email') as HTMLInputElement,
    { target: { value: 'ops@example.com' } }
  )
  fireEvent.submit(view.container.querySelector('form') as HTMLFormElement)
  await waitFor(() => expect(sent).toBeDefined())
  expect(sent).toMatchObject({
    letsencrypt: { email: 'ops@example.com', key_algorithm: 'ecdsa-p256' },
  })
})
