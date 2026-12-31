// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterEach, expect, test } from 'bun:test'
import { cleanup, fireEvent, render, waitFor } from '@testing-library/react'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter, Route, Routes } from 'react-router'
import { BreadcrumbProvider } from '@/contexts/BreadcrumbContext'
import { SettingsLayout } from '@/components/settings/SettingsLayout'
import { client as apiClient } from '@/api/client/client.gen'
import type { UserResponse } from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { restoreApiClient } from '@/test/api-client'
import { AddNotificationProvider } from './AddNotificationProvider'

function renderPage(search = '') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications/new' + search]}>
        <BreadcrumbProvider>
          <AddNotificationProvider />
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return markup
}

test('provider choices are native buttons and progress has readable labels', () => {
  const markup = renderPage()
  expect(markup).toContain('Setup progress')
  expect(markup).toContain('How should notifications reach you?')
  expect(markup).toMatch(/<button[^>]*>[\s\S]*?Slack/)
  expect(markup.match(/<h1/g)).toHaveLength(1)
})

test('settings route wraps provider wizard in exactly one page container', () => {
  const markup = renderToStaticMarkup(
    <QueryClientProvider client={new QueryClient()}>
      <MemoryRouter initialEntries={['/settings/notifications/new']}>
        <BreadcrumbProvider>
          <Routes>
            <Route path="/settings" element={<SettingsLayout />}>
              <Route
                path="notifications/new"
                element={<AddNotificationProvider />}
              />
            </Route>
          </Routes>
        </BreadcrumbProvider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  expect(markup.match(/data-page-container/g)).toHaveLength(1)
  expect(markup).not.toContain('lg:w-4/5')
})

test('a valid URL restores configuration, without credentials in the URL', () => {
  const markup = renderPage('?step=configuration&provider=slack')
  expect(markup).toContain('Configure Slack')
  expect(markup).toContain('form="add-notification-provider-form"')
  expect(markup).toContain('Webhook URL')
  expect(markup).not.toContain('Provider type')
})

test('unavailable providers and forged completion return to provider selection', () => {
  expect(renderPage('?step=configuration&provider=coming-soon')).toContain(
    'How should notifications reach you?'
  )
  expect(renderPage('?step=complete&provider=slack')).not.toContain(
    'Ready to send notifications'
  )
})

function renderAs(role: string, search = '') {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const user: UserResponse = {
    id: 1,
    name: 'Operator',
    username: 'operator',
    avatar_url: '',
    mfa_enabled: false,
    role,
  }
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications/new' + search]}>
        <AuthContext.Provider
          value={{
            user,
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <BreadcrumbProvider>
            <AddNotificationProvider />
          </BreadcrumbProvider>
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

const originalConfig = apiClient.getConfig()

afterEach(() => {
  cleanup()
  restoreApiClient(originalConfig)
})

test('a member sees Email as unavailable, with the reason, and other types stay usable', () => {
  const view = renderAs('user')
  const email = view.getByRole('button', { name: /^Email/ })
  expect(email.hasAttribute('disabled')).toBe(true)
  expect(email.textContent).toContain(
    'Only administrators can add email providers'
  )
  const webhook = view.getByRole('button', { name: /^Webhook/ })
  expect(webhook.hasAttribute('disabled')).toBe(false)
})

test('a member following a link to the email form lands on the picker with the reason', () => {
  const view = renderAs('user', '?step=configuration&provider=email')
  expect(view.queryByText('Configure Email')).toBeNull()
  expect(view.queryByText('SMTP username')).toBeNull()
  expect(view.getByText('How should notifications reach you?')).toBeTruthy()
  expect(
    view.getByText('Only administrators can add email providers.')
  ).toBeTruthy()
})

test('a member still configures a webhook', () => {
  const view = renderAs('user', '?step=configuration&provider=webhook')
  expect(view.getByText('Configure Webhook')).toBeTruthy()
})

test('an administrator picks and configures Email', () => {
  let view = renderAs('admin')
  const email = view.getByRole('button', { name: /^Email/ })
  expect(email.hasAttribute('disabled')).toBe(false)
  expect(email.textContent).not.toContain('Only administrators')
  view.unmount()
  view = renderAs('admin', '?step=configuration&provider=email')
  expect(view.getByText('Configure Email')).toBeTruthy()
  expect(
    view.queryByText('Only administrators can add email providers.')
  ).toBeNull()
})

test('a refused create says it needs an administrator, not to check the configuration', async () => {
  apiClient.setConfig({
    baseUrl: 'https://console.example.test/api',
    fetch: Object.assign(
      async () =>
        Response.json(
          {
            type: 'https://temps.sh/probs/insufficient-permissions',
            title: 'Instance Administrator Required',
            status: 403,
            detail: 'Only an instance administrator can create this provider',
          },
          { status: 403 }
        ),
      { preconnect: fetch.preconnect }
    ),
  })
  const view = renderAs('user', '?step=configuration&provider=webhook')
  fireEvent.change(view.getByLabelText('Name'), {
    target: { value: 'Team hook' },
  })
  fireEvent.change(view.getByLabelText('Webhook URL'), {
    target: { value: 'https://hooks.example.com/notify' },
  })
  fireEvent.click(view.getByRole('button', { name: 'Add provider' }))
  await waitFor(() =>
    expect(view.getByText('Requires an administrator')).toBeTruthy()
  )
  expect(view.queryByText(/Check the configuration/)).toBeNull()
})
