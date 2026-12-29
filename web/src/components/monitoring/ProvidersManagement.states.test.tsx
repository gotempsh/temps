// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import type { QueryKey } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { getAccountEmailSetupQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type {
  AccountEmailSetupResponse,
  NotificationProviderResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { ProvidersManagement } from './ProvidersManagement'
import { allNotificationProvidersOptions } from './provider-queries'

const listKey = allNotificationProvidersOptions().queryKey
const setupKey = getAccountEmailSetupQueryKey()

function setup(
  overrides: Partial<AccountEmailSetupResponse> = {}
): AccountEmailSetupResponse {
  return {
    configured: false,
    email_providers: 1,
    marked_providers: [],
    setup_path: '/settings/notifications',
    ...overrides,
  }
}

const serverError = {
  title: 'Internal Server Error',
  status: 500,
  detail: 'Failed to list notification providers: database unavailable',
}
const forbidden = {
  title: 'Forbidden',
  status: 403,
  detail: 'Requires NotificationProvidersRead permission',
}

function signedIn(role: string): UserResponse {
  return {
    id: 1,
    name: 'Operator',
    username: 'operator',
    avatar_url: '',
    mfa_enabled: false,
    role,
  }
}

function createClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
}

function fail(client: QueryClient, queryKey: QueryKey, error: unknown) {
  client
    .getQueryCache()
    .build(client, { queryKey })
    .setState({ status: 'error', error: error as Error, fetchStatus: 'idle' })
}

function render(client: QueryClient, role = 'admin') {
  return renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications']}>
        <AuthContext.Provider
          value={{
            user: signedIn(role),
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <ProvidersManagement />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
}

test('verified empty provider list explains the page and offers Add Provider', () => {
  const client = createClient()
  client.setQueryData(listKey, [] as NotificationProviderResponse[])
  const html = render(client)
  expect(html).toContain('No notification providers configured')
  expect(html).toContain('Add your first notification provider')
  expect(html).toContain('Add provider')
  expect(html).not.toContain('Only administrators can')
  // The compact variant: no 400px legacy panel.
  expect(html).toContain('min-h-60')
  expect(html).not.toContain('min-h-[400px]')
  client.clear()
})

test('empty provider list offers no Add Provider to a non-administrator', () => {
  const client = createClient()
  client.setQueryData(listKey, [] as NotificationProviderResponse[])
  const html = render(client, 'reader')
  expect(html).toContain('No notification providers configured')
  expect(html).not.toContain('Add provider')
  expect(html).toContain('Only administrators can add or change providers')
  client.clear()
})

for (const error of [serverError, new TypeError('Failed to fetch')]) {
  test(`failed provider read is not an empty list: ${String(error)}`, () => {
    const client = createClient()
    fail(client, listKey, error)
    const html = render(client)
    expect(html).toContain('Notification providers unavailable')
    expect(html).toContain('Retry')
    expect(html).not.toContain('No notification providers configured')
    expect(html).not.toContain('Add provider')
    client.clear()
  })
}

test('forbidden provider read says access denied and offers no retry', () => {
  const client = createClient()
  fail(client, listKey, forbidden)
  const html = render(client, 'reader')
  expect(html).toContain('Notification providers: access denied')
  expect(html).toContain(forbidden.detail)
  expect(html).not.toContain('No notification providers configured')
  expect(html).not.toContain('>Retry<')
  client.clear()
})

function emailProvider(
  overrides: Partial<NotificationProviderResponse> = {}
): NotificationProviderResponse {
  return {
    id: 3,
    name: 'Account SMTP',
    provider_type: 'email',
    config: { from_address: 'accounts@example.com' },
    enabled: true,
    use_for_account_email: false,
    created_at: '2026-12-01T00:00:00Z',
    updated_at: '2026-12-01T00:00:00Z',
    ...overrides,
  }
}

test('an email provider has an Account emails switch that reflects its flag', () => {
  const client = createClient()
  client.setQueryData(listKey, [emailProvider({ use_for_account_email: true })])
  const html = render(client)
  expect(html).toContain('aria-label="Use Account SMTP for account emails"')
  expect(html).toMatch(
    /aria-label="Use Account SMTP for account emails"[^>]*aria-checked="true"|aria-checked="true"[^>]*aria-label="Use Account SMTP for account emails"/
  )
  expect(html).not.toContain('No provider is set for account emails')
  client.clear()
})

test('a non-email provider has no Account emails switch', () => {
  const client = createClient()
  client.setQueryData(listKey, [
    emailProvider({ use_for_account_email: true }),
    emailProvider({
      id: 4,
      name: 'Team Slack',
      provider_type: 'slack',
      config: { channel: '#ops' },
    }),
  ])
  const html = render(client)
  expect(html).not.toContain('Use Team Slack for account emails')
  client.clear()
})

test('no marked email provider says account emails are not sent and how to fix it', () => {
  const client = createClient()
  client.setQueryData(listKey, [emailProvider()])
  client.setQueryData(setupKey, setup())
  const html = render(client)
  expect(html).toContain('No provider is set for account emails')
  expect(html).toContain('Password reset and email verification are not sent')
  expect(html).toContain('Turn on Account emails for an enabled email provider')
  client.clear()
})

test('the Account emails switch is read-only for a non-administrator', () => {
  const client = createClient()
  client.setQueryData(listKey, [emailProvider()])
  client.setQueryData(setupKey, setup())
  const html = render(client, 'user')
  expect(html).toMatch(
    /aria-label="Use Account SMTP for account emails"[^>]*disabled=""|disabled=""[^>]*aria-label="Use Account SMTP for account emails"/
  )
  expect(html).toContain('An administrator must choose the provider')
  client.clear()
})

test('a member sees email providers but no controls that would be refused', () => {
  const client = createClient()
  client.setQueryData(listKey, [
    emailProvider(),
    emailProvider({
      id: 4,
      name: 'Team Slack',
      provider_type: 'slack',
      config: { channel: '#ops' },
    }),
  ])
  const html = render(client, 'user')
  // The email row: state is visible, every control is off, and it says why.
  expect(html).toContain('Only administrators can change email providers')
  expect(html).toMatch(
    /aria-label="Enable Account SMTP"[^>]*disabled=""|disabled=""[^>]*aria-label="Enable Account SMTP"/
  )
  expect(html).not.toContain('aria-label="Actions for Account SMTP"')
  // Other provider types keep working for a member.
  expect(html).toContain('aria-label="Actions for Team Slack"')
  expect(html).not.toMatch(
    /aria-label="Enable Team Slack"[^>]*disabled=""|disabled=""[^>]*aria-label="Enable Team Slack"/
  )
  client.clear()
})

test('an administrator keeps every control on email providers', () => {
  const client = createClient()
  client.setQueryData(listKey, [emailProvider()])
  const html = render(client)
  expect(html).toContain('aria-label="Actions for Account SMTP"')
  expect(html).not.toContain('Only administrators can change email providers')
  expect(html).not.toMatch(
    /aria-label="Enable Account SMTP"[^>]*disabled=""|disabled=""[^>]*aria-label="Enable Account SMTP"/
  )
  client.clear()
})

test('the notice comes from the server setup, not the rows on screen', () => {
  const client = createClient()
  // The page shows an unmarked provider; the server knows another one,
  // not on screen, is marked and enabled.
  client.setQueryData(listKey, [emailProvider()])
  client.setQueryData(
    setupKey,
    setup({
      configured: true,
      email_providers: 2,
      marked_providers: [{ id: 9, name: 'Account mail', enabled: true }],
    })
  )
  const html = render(client)
  expect(html).not.toContain('No provider is set for account emails')
  expect(html).not.toContain('Account emails are not sent')
  client.clear()
})

test('no email provider at all asks for one to be added', () => {
  const client = createClient()
  client.setQueryData(listKey, [] as NotificationProviderResponse[])
  client.setQueryData(setupKey, setup({ email_providers: 0 }))
  const html = render(client)
  expect(html).toContain('Add an email provider and turn on Account emails')
  client.clear()
})

test('a marked but disabled provider says enabling it is the step left', () => {
  const client = createClient()
  client.setQueryData(listKey, [
    emailProvider({ enabled: false, use_for_account_email: true }),
  ])
  client.setQueryData(
    setupKey,
    setup({
      marked_providers: [{ id: 3, name: 'Account SMTP', enabled: false }],
    })
  )
  const html = render(client)
  expect(html).toContain('The account email provider is disabled')
  // Said in the notice and on the row.
  expect(
    html.split(
      'Account SMTP is marked for account emails but is disabled. Enable it to send password reset and verification emails.'
    ).length - 1
  ).toBe(2)
  expect(html).not.toContain('Turn on Account emails for an enabled')
  client.clear()
})

test('a member is told an administrator must enable the marked provider', () => {
  const client = createClient()
  client.setQueryData(listKey, [
    emailProvider({ enabled: false, use_for_account_email: true }),
  ])
  client.setQueryData(
    setupKey,
    setup({
      marked_providers: [{ id: 3, name: 'Account SMTP', enabled: false }],
    })
  )
  const html = render(client, 'user')
  expect(html).toContain('An administrator must enable Account SMTP.')
  client.clear()
})

test('a failed setup check is not reported as a missing provider', () => {
  const client = createClient()
  client.setQueryData(listKey, [emailProvider()])
  fail(client, setupKey, serverError)
  const html = render(client)
  expect(html).toContain('Account email setup unavailable')
  expect(html).toContain('Retry')
  expect(html).not.toContain('No provider is set for account emails')
  client.clear()
})
