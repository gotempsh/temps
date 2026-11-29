// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { render as mount } from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { ControlPlaneReachStatus, UserResponse } from '@/api/client'
import { getControlPlaneReachQueryKey } from '@/api/client/@tanstack/react-query.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { installBrowserWindow } from '@/test/dom'
import { ControlPlaneReachBanner } from './ControlPlaneReachBanner'

installBrowserWindow()

function render(
  reach: Partial<ControlPlaneReachStatus> | undefined,
  { role = 'admin', path = '/projects' } = {}
) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  if (reach) client.setQueryData(getControlPlaneReachQueryKey(), reach)
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[path]}>
        <AuthContext.Provider
          value={{
            user: {
              id: 1,
              name: 'Example User',
              username: 'example',
              avatar_url: '',
              mfa_enabled: false,
              role,
            },
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <ControlPlaneReachBanner />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return html
}

const unset: Partial<ControlPlaneReachStatus> = {
  api_url: 'http://localho.st/api',
  state: 'not_reachable',
  cause: 'address',
  reason:
    'No external URL is set for this Temps instance, so containers are given TEMPS_API_URL=http://localho.st/api, which points at the container itself.',
  fix: 'Set the external URL under Settings to an address containers can reach, then redeploy the apps that need it.',
  setup_path: '/settings',
  alarm_id: 7,
  since: '2026-01-01T00:00:00Z',
}

test('an administrator sets the address inline while apps are affected', () => {
  const html = render(unset)
  expect(html).toContain('role="alert"')
  expect(html).toContain('Deployed apps cannot reach Temps')
  expect(html).toContain('aria-label="External URL"')
  expect(html).toContain('Save address')
  expect(html).toContain('href="/settings#external-url"')
  expect(html).toContain('No external URL is set')
  expect(html).toContain('then redeploy the apps that need it')
  expect(html).toContain('Not now')
})

test('a connection that does not open is explained without an address form', () => {
  const html = render({
    ...unset,
    api_url: 'https://temps.example.com/api',
    cause: 'connection',
    reason:
      'Containers are given TEMPS_API_URL=https://temps.example.com/api, and a connection to it from inside a running container did not open (connection refused).',
    fix: 'Check that temps.example.com:443 resolves to this machine from inside the Docker network.',
  })
  expect(html).toContain('Deployed apps cannot reach Temps')
  expect(html).toContain('connection refused')
  expect(html).toContain('href="/settings#external-url"')
  expect(html).not.toContain('Save address')
})

test('someone who cannot change settings is told who can', () => {
  const html = render(unset, { role: 'user' })
  expect(html).toContain('Deployed apps cannot reach Temps')
  expect(html).toContain('Ask an administrator to change the external URL.')
  expect(html).not.toContain('Save address')
  expect(html).not.toContain('href="/settings#external-url"')
})

test('it is a setup step, not a banner, until a deployed app is affected', () => {
  expect(render({ ...unset, alarm_id: null, since: null })).toBe('')
})

test('it is hidden when apps reach Temps, nothing was checked, or nothing is known', () => {
  expect(render({ ...unset, state: 'reachable', cause: null })).toBe('')
  expect(render({ ...unset, state: 'unknown', cause: null })).toBe('')
  expect(render(undefined)).toBe('')
})

test('the settings page says it next to the field instead', () => {
  expect(render(unset, { path: '/settings' })).toBe('')
})

test('a console left open asks again, so a new alarm appears and a cleared one goes', () => {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false, staleTime: Infinity } },
  })
  client.setQueryData(getControlPlaneReachQueryKey(), unset)
  const user = { id: 1, role: 'user' } as unknown as UserResponse
  const view = mount(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/projects']}>
        <AuthContext.Provider
          value={{
            user,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <ControlPlaneReachBanner />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  const intervals = client
    .getQueryCache()
    .findAll({ queryKey: getControlPlaneReachQueryKey() })
    .flatMap((query) => query.observers)
    .map((observer) => observer.options.refetchInterval)
  view.unmount()
  client.clear()

  expect(intervals).toEqual([120_000])
})
