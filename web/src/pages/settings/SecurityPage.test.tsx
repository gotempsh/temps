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
  within,
} from '@testing-library/react'
import { MemoryRouter } from 'react-router'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { installBrowserWindow } from '@/test/dom'
import { jsonResponse, mockApi } from '@/test/fetch-mock'
import { SecurityPage } from './SecurityPage'

installBrowserWindow()
afterEach(cleanup)

function renderPage() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false }, mutations: { retry: false } },
  })
  return render(
    <AuthContext.Provider
      value={{
        user: { id: 1, role: 'admin' } as UserResponse,
        isLoading: false,
        error: null,
        logout: async () => {},
        refetch: () => {},
      }}
    >
      <QueryClientProvider client={client}>
        <BreadcrumbProvider>
          <MemoryRouter initialEntries={['/settings/security']}>
            <SecurityPage />
          </MemoryRouter>
        </BreadcrumbProvider>
      </QueryClientProvider>
    </AuthContext.Provider>
  )
}

test('the session lifetime cannot be edited while a save is in flight', async () => {
  // The save reads the stored settings before it writes; holding that read
  // keeps the save in flight.
  let saving = false
  let finishSave: () => void = () => {}
  mockApi({
    'GET /settings': async () => {
      if (saving) {
        await new Promise<void>((resolve) => {
          finishSave = resolve
        })
      }
      return jsonResponse({ session_lifetime_hours: 168 })
    },
  })
  const view = renderPage()
  const lifetime = () =>
    view.container.querySelector<HTMLInputElement>('#session-lifetime-hours')!
  await waitFor(() => expect(lifetime().value).toBe('168'))
  expect(lifetime().readOnly).toBe(false)

  await act(async () => {
    fireEvent.change(lifetime(), { target: { value: '12' } })
  })
  saving = true
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  // An edit typed now would be dropped by the reset after the save.
  await waitFor(() => expect(lifetime().readOnly).toBe(true))
  // The field is still part of the form: read-only, not disabled.
  expect(lifetime().disabled).toBe(false)

  await act(async () => {
    finishSave()
  })
  await waitFor(() => expect(lifetime().readOnly).toBe(false))
})

test('requiring a second factor from everybody is saved on its own', async () => {
  const stored = {
    preview_domain: 'apps.example.test',
    session_lifetime_hours: 168,
    require_mfa_for_all_users: false,
    require_mfa_for_admins: false,
  }
  const saves: Record<string, unknown>[] = []
  mockApi({
    'GET /settings': () => jsonResponse(stored),
    'GET /users': () =>
      jsonResponse([
        { user: { id: 1, mfa_enabled: true }, roles: [{ name: 'admin' }] },
        { user: { id: 2, mfa_enabled: false }, roles: [{ name: 'user' }] },
      ]),
    'PUT /settings': async (request: Request) => {
      const body = (await request.json()) as Record<string, unknown>
      saves.push(body)
      return jsonResponse({ ...stored, ...body })
    },
  })
  const view = renderPage()
  const everybody = await waitFor(() =>
    view.getByRole('switch', { name: 'Everybody' })
  )
  await waitFor(() =>
    expect(view.queryByText('1 person has no second factor')).not.toBeNull()
  )
  await act(async () => {
    fireEvent.click(everybody)
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() => expect(saves).toHaveLength(1))
  expect(saves[0].require_mfa_for_all_users).toBe(true)
  expect(saves[0].require_mfa_for_admins).toBeUndefined()
})

test('asking again before sensitive actions is saved on its own', async () => {
  const stored = {
    preview_domain: 'apps.example.test',
    session_lifetime_hours: 168,
    require_mfa_for_sensitive_actions: false,
  }
  const saves: Record<string, unknown>[] = []
  mockApi({
    'GET /settings': () => jsonResponse(stored),
    'PUT /settings': async (request: Request) => {
      const body = (await request.json()) as Record<string, unknown>
      saves.push(body)
      return jsonResponse({ ...stored, ...body })
    },
  })
  const view = renderPage()
  const again = await waitFor(() =>
    view.getByRole('switch', { name: 'Again before sensitive actions' })
  )
  expect(again.getAttribute('aria-checked')).toBe('false')
  await act(async () => {
    fireEvent.click(again)
  })
  expect(again.getAttribute('aria-checked')).toBe('true')
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() => expect(saves).toHaveLength(1))
  expect(saves[0].require_mfa_for_sensitive_actions).toBe(true)
  expect(saves[0].require_mfa_for_all_users).toBeUndefined()
  expect(saves[0].require_mfa_for_admins).toBeUndefined()
})

test('the rule a new installation waits to start can be kept off', async () => {
  const hint = 'Starts once an administrator has a second factor.'
  for (const waiting of [true, false]) {
    const saves: Array<Record<string, unknown>> = []
    mockApi({
      'PUT /settings': async (request) => {
        const body = (await request.json()) as Record<string, unknown>
        saves.push(body)
        return jsonResponse({ preview_domain: 'apps.example.test', ...body })
      },
      'GET /settings': () =>
        jsonResponse({
          preview_domain: 'apps.example.test',
          session_lifetime_hours: 168,
          require_mfa_for_sensitive_actions: false,
          second_factor_awaits_administrator: waiting,
        }),
    })
    const view = renderPage()
    const again = await waitFor(() =>
      view.getByRole('switch', { name: 'Again before sensitive actions' })
    )
    await waitFor(() =>
      expect(again.getAttribute('aria-checked')).toBe(String(waiting))
    )
    expect(view.container.textContent?.includes(hint)).toBe(waiting)
    if (waiting) {
      await act(async () => {
        fireEvent.click(again)
      })
      expect(view.container.textContent?.includes(hint)).toBe(false)
      await act(async () => {
        fireEvent.click(view.getByRole('button', { name: 'Save' }))
      })
      await waitFor(() => expect(saves).toHaveLength(1))
      expect(saves[0].require_mfa_for_sensitive_actions).toBe(false)
      expect(saves[0].second_factor_awaits_administrator).toBe(false)
    }
    view.unmount()
  }
})

test('requiring it from everybody waits for your own second factor', async () => {
  let required = false
  mockApi({
    'GET /settings': () =>
      jsonResponse({
        preview_domain: 'apps.example.test',
        session_lifetime_hours: 168,
        require_mfa_for_all_users: required,
        require_mfa_for_admins: false,
      }),
    'GET /user/me': () => jsonResponse({ id: 1, mfa_enabled: false }),
  })
  const everybody = (page: ReturnType<typeof renderPage>) =>
    page.getByRole('switch', { name: 'Everybody' }) as HTMLButtonElement
  const view = renderPage()
  const link = await waitFor(() =>
    view.getByRole('link', { name: 'Set up your own second factor' })
  )
  expect(link.getAttribute('href')).toBe('/account')
  expect(everybody(view).disabled).toBe(true)
  view.unmount()

  // Already on: it can still be turned off.
  required = true
  const on = renderPage()
  await waitFor(() =>
    expect(everybody(on).getAttribute('aria-checked')).toBe('true')
  )
  expect(everybody(on).disabled).toBe(false)
  expect(
    on.queryByRole('link', { name: 'Set up your own second factor' })
  ).toBeNull()
})

test('loosening a sign-in rule asks for the second factor and saves again', async () => {
  const stored = {
    preview_domain: 'apps.example.test',
    session_lifetime_hours: 168,
    session_idle_minutes: 30,
  }
  const saves: Record<string, unknown>[] = []
  let verified = false
  mockApi({
    'GET /settings': () => jsonResponse(stored),
    'POST /auth/step-up': () => {
      verified = true
      return jsonResponse({ expires_at: '2030-01-01T00:00:00Z' })
    },
    'PUT /settings': async (request: Request) => {
      saves.push((await request.json()) as Record<string, unknown>)
      return verified
        ? jsonResponse({ message: 'saved' })
        : jsonResponse(
            {
              title: 'Additional Verification Required',
              detail: 'Requires recent MFA verification',
              error_code: 'STEP_UP_REQUIRED',
              mfa_setup_required: false,
            },
            428
          )
    },
  })
  const view = renderPage()
  const idle = () =>
    view.container.querySelector<HTMLInputElement>('#session-idle-minutes')!
  await waitFor(() => expect(idle().value).toBe('30'))
  await act(async () => {
    fireEvent.change(idle(), { target: { value: '' } })
  })
  await act(async () => {
    fireEvent.click(view.getByRole('button', { name: 'Save' }))
  })
  await waitFor(() => expect(saves).toHaveLength(1))
  expect(saves[0].session_idle_minutes).toBeNull()

  // The edit survives the refusal, and verifying sends it again.
  const dialog = await waitFor(() => view.getByRole('dialog'))
  expect(idle().value).toBe('')
  await act(async () => {
    fireEvent.change(dialog.querySelector('input')!, {
      target: { value: '123456' },
    })
  })
  await act(async () => {
    fireEvent.click(within(dialog).getByRole('button', { name: /verify/i }))
  })
  await waitFor(() => expect(saves).toHaveLength(2))
  expect(saves[1].session_idle_minutes).toBeNull()
})

const advanced = (view: ReturnType<typeof render>) =>
  view.container.querySelector(
    'details[data-advanced-settings]'
  ) as HTMLDetailsElement

test('what few installs set is folded under Advanced while it is unset', async () => {
  mockApi({
    'GET /settings': () => jsonResponse({ session_lifetime_hours: 168 }),
  })
  const view = renderPage()
  await waitFor(() => expect(advanced(view)).toBeTruthy())
  const fold = advanced(view)
  expect(fold.open).toBe(false)
  expect(fold.querySelector('summary')?.textContent).toBe(
    'AdvancedProxy client IP, trusted private networks'
  )
  expect(fold.querySelector('#trusted-private-network-settings')).toBeTruthy()
  expect(fold.querySelector('#trust-loopback-forwarded-ip')).toBeTruthy()
  // What every install decides stays in the open.
  expect(fold.querySelector('#session-settings')).toBeNull()
})

test('an install that trusts a private network sees it without unfolding', async () => {
  mockApi({
    'GET /settings': () =>
      jsonResponse({
        session_lifetime_hours: 168,
        trusted_private_networks: ['192.0.2.20/32'],
        trust_loopback_forwarded_ip: true,
      }),
  })
  const view = renderPage()
  await waitFor(() => expect(advanced(view)?.open).toBe(true))
  expect(advanced(view).querySelector('[data-advanced-set]')?.textContent).toBe(
    '2 set'
  )
})
