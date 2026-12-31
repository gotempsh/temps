// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { MemoryRouter, Route, Routes } from 'react-router'
import { Welcome } from './Welcome'

import { EVERYTHING, SIMPLE } from '@/lib/console-areas/areas'
import {
  CONSOLE_AREAS_KEY,
  readStoredConsoleAreas,
  writeConsoleAreas,
} from '@/lib/console-areas/store'

installBrowserWindow()
afterEach(cleanup)

const user = (role: string): UserResponse => ({
  id: 3,
  name: 'Example User',
  username: 'example',
  avatar_url: '',
  mfa_enabled: false,
  role,
})

test('a non-admin on /welcome is told setup is for administrators, not left loading', () => {
  const api = mockApi({})
  try {
    const client = new QueryClient({
      defaultOptions: { queries: { retry: false } },
    })
    const view = render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={['/welcome']}>
          <AuthContext.Provider
            value={{
              user: user('user'),
              isLoading: false,
              error: null,
              logout: async () => {},
              refetch: () => {},
            }}
          >
            <BreadcrumbProvider>
              <Welcome />
            </BreadcrumbProvider>
          </AuthContext.Provider>
        </MemoryRouter>
      </QueryClientProvider>
    )
    expect(view.queryByRole('status', { name: 'Loading setup' })).toBeNull()
    expect(view.getByRole('note').textContent).toContain(
      'Only administrators can set up this install.'
    )
    // Skip setup is an administrator's write; it is not offered.
    expect(view.queryByRole('button', { name: 'Skip setup' })).toBeNull()
    // Nothing is asked of the server on the administrator's behalf.
    expect(api.calls).toEqual([])
  } finally {
    api.restore()
  }
})

test('the reach step waits for the settings, and starts from the domain they serve', async () => {
  let answerSettings: (response: Response) => void = () => {}
  const api = mockApi({
    'GET /settings/onboarding': () => jsonResponse({ done: [], later: [] }),
    'GET /platform/host-facts': () =>
      jsonResponse({
        public_ip: '203.0.113.7',
        inbound: { checked: false },
        tailscale: { running: false },
      }),
    'GET /settings': () =>
      new Promise<Response>((resolve) => {
        answerSettings = resolve
      }),
  })
  try {
    const view = render(
      <QueryClientProvider
        client={
          new QueryClient({ defaultOptions: { queries: { retry: false } } })
        }
      >
        <MemoryRouter initialEntries={['/welcome?step=reach']}>
          <AuthContext.Provider
            value={{
              user: user('admin'),
              isLoading: false,
              error: null,
              logout: async () => {},
              refetch: () => {},
            }}
          >
            <BreadcrumbProvider>
              <Welcome />
            </BreadcrumbProvider>
          </AuthContext.Provider>
        </MemoryRouter>
      </QueryClientProvider>
    )
    await view.findByRole('status', { name: 'Reading this machine' })
    await waitFor(() =>
      expect(api.calls).toContainEqual({ method: 'GET', path: '/settings' })
    )
    expect(view.queryByText('Who should reach your apps?')).toBeNull()
    answerSettings(
      jsonResponse({
        preview_domain: '203-0-113-7.sslip.io',
        on_demand_tls: { enabled: true },
      })
    )
    await view.findByText('Who should reach your apps?')
    fireEvent.click(view.getByRole('button', { name: 'Continue' }))
    expect(
      view
        .getByRole('radio', { name: /Open ports 80 and 443/ })
        .getAttribute('aria-checked')
    ).toBe('true')
  } finally {
    api.restore()
  }
})

function renderAdmin(entry: string) {
  return render(
    <QueryClientProvider
      client={
        new QueryClient({
          defaultOptions: {
            queries: { retry: false },
            mutations: { retry: false },
          },
        })
      }
    >
      <MemoryRouter initialEntries={[entry]}>
        <AuthContext.Provider
          value={{
            user: user('admin'),
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <BreadcrumbProvider>
            <Routes>
              <Route path="/welcome" element={<Welcome />} />
              <Route path="/projects" element={<p>All projects page</p>} />
            </Routes>
          </BreadcrumbProvider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('a fresh install opens on deploying something, with the one-click sample chosen', async () => {
  const api = mockApi({
    'GET /settings/onboarding': () => jsonResponse({ done: [], later: [] }),
    'GET /api-keys/ai-harness/status': () =>
      jsonResponse({ status: 'missing', reason: null, connected_via: null }),
    'GET /projects': () =>
      jsonResponse({ projects: [], page: 1, per_page: 20, total: 0 }),
  })
  try {
    const view = renderAdmin('/welcome')
    await view.findByText('What should go live first?')
    await view.findByText(/No agent is connected yet/)
    expect(
      view
        .getByRole('radio', { name: /A sample app/ })
        .getAttribute('aria-checked')
    ).toBe('true')
    // Nothing about the machine or the network is asked first.
    expect(view.queryByRole('button', { name: 'Finish setup' })).toBeNull()
    expect(view.queryByText('Who should reach your apps?')).toBeNull()
  } finally {
    api.restore()
  }
})

/** An install whose only step left is the machine check. */
function lastStepApi(patches: unknown[]) {
  return mockApi({
    'GET /settings/onboarding': () =>
      jsonResponse({
        done: ['app', 'agents', 'reach'],
        later: [],
      }),
    'GET /platform/host-facts': () =>
      jsonResponse({
        hostname: 'box-01',
        cpu_cores: 2,
        memory: { total_bytes: 4 * 1024 ** 3, available_bytes: 3 * 1024 ** 3 },
        swap_total_bytes: 0,
        disk: {
          mount_point: '/',
          total_bytes: 80 * 1024 ** 3,
          available_bytes: 60 * 1024 ** 3,
        },
        docker: { running: true, version: '27.3.1' },
        ports: [],
        public_ip: '203.0.113.7',
        tailscale: { running: false, magic_dns: false },
        inbound: { checked: false },
      }),
    'PATCH /settings/onboarding': async (request) => {
      patches.push(await request.json())
      return jsonResponse({
        done: ['app', 'agents', 'reach', 'host'],
        later: [],
        completed: true,
      })
    },
  })
}

test('passing the machine check finishes setup, then asks once how much the menus list', async () => {
  localStorage.removeItem(CONSOLE_AREAS_KEY)
  const patches: unknown[] = []
  const api = lastStepApi(patches)
  try {
    const view = renderAdmin('/welcome')
    fireEvent.click(await view.findByRole('button', { name: 'Finish setup' }))
    await view.findByText('How much do you want to see?')
    // The server's flow is finished before the browser's question.
    expect(patches).toEqual([{ done: ['host'], completed: true }])
    // The short console is selected, and nothing is stored until Continue.
    expect(
      view
        .getByRole('radio', { name: /Start simple/ })
        .getAttribute('aria-checked')
    ).toBe('true')
    expect(readStoredConsoleAreas()).toBeNull()
    expect(view.getByText(/change this later in Settings/)).toBeTruthy()
    fireEvent.click(view.getByRole('button', { name: 'Continue' }))
    await view.findByText('All projects page')
    expect(readStoredConsoleAreas()).toEqual(SIMPLE)
  } finally {
    api.restore()
    localStorage.removeItem(CONSOLE_AREAS_KEY)
  }
})

test('"Show everything" on the last question keeps every area in the menus', async () => {
  localStorage.removeItem(CONSOLE_AREAS_KEY)
  const api = lastStepApi([])
  try {
    const view = renderAdmin('/welcome?step=view')
    fireEvent.click(await view.findByRole('radio', { name: /Show everything/ }))
    fireEvent.click(view.getByRole('button', { name: 'Continue' }))
    await view.findByText('All projects page')
    expect(readStoredConsoleAreas()).toEqual(EVERYTHING)
  } finally {
    api.restore()
    localStorage.removeItem(CONSOLE_AREAS_KEY)
  }
})

test('a browser that already chose its menus is not asked again', async () => {
  writeConsoleAreas({ base: 'everything', except: ['email'] })
  const api = lastStepApi([])
  try {
    const view = renderAdmin('/welcome')
    fireEvent.click(await view.findByRole('button', { name: 'Finish setup' }))
    await view.findByText('All projects page')
    expect(readStoredConsoleAreas()).toEqual({
      base: 'everything',
      except: ['email'],
    })
  } finally {
    api.restore()
    localStorage.removeItem(CONSOLE_AREAS_KEY)
  }
})

test('skipping setup starts a browser that never chose on the short console', async () => {
  localStorage.removeItem(CONSOLE_AREAS_KEY)
  const api = lastStepApi([])
  try {
    const view = renderAdmin('/welcome')
    fireEvent.click(await view.findByRole('button', { name: 'Skip setup' }))
    await view.findByText('All projects page')
    expect(readStoredConsoleAreas()).toEqual(SIMPLE)
  } finally {
    api.restore()
    localStorage.removeItem(CONSOLE_AREAS_KEY)
  }
})

test('skipping setup leaves a choice already made as it is', async () => {
  writeConsoleAreas(EVERYTHING)
  const api = lastStepApi([])
  try {
    const view = renderAdmin('/welcome')
    fireEvent.click(await view.findByRole('button', { name: 'Skip setup' }))
    await view.findByText('All projects page')
    expect(readStoredConsoleAreas()).toEqual(EVERYTHING)
  } finally {
    api.restore()
    localStorage.removeItem(CONSOLE_AREAS_KEY)
  }
})
