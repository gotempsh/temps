// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { getSecurityNotificationsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  SecurityNotificationsResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { SecurityNotificationsManagement } from './SecurityNotificationsManagement'
import {
  securityNotificationLosses,
  securityNotificationsGap,
} from './security-notifications'

const key = getSecurityNotificationsOptions().queryKey

function response(
  overrides: Partial<SecurityNotificationsResponse> = {}
): SecurityNotificationsResponse {
  return {
    configured: true,
    reason: null,
    setup_path: null,
    events: [
      {
        key: 'administrator_granted',
        label: 'Administrator created or promoted',
        description:
          'A user is created with an administrator role, or an existing user is given one.',
        severity: 'critical',
        enabled: true,
        can_be_turned_off: true,
        updated_at: null,
      },
      {
        key: 'security_notification_settings_changed',
        label: 'Security notifications changed',
        description:
          'A security notification is turned on or off. Always sent.',
        severity: 'critical',
        enabled: true,
        can_be_turned_off: false,
        updated_at: null,
      },
    ],
    delivery: [],
    dropped_events: 0,
    undelivered_events: 0,
    failed_events: 0,
    queue_capacity: 256,
    remembered_networks_per_account: 16,
    ...overrides,
  }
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

function render(
  data: SecurityNotificationsResponse,
  role = 'admin',
  refreshError?: Error
) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, staleTime: Infinity },
    },
  })
  client.setQueryData(key, data)
  if (refreshError) {
    // The settings were read once, then a background refresh failed.
    client
      .getQueryCache()
      .find({ queryKey: key })
      ?.setState({ status: 'error', error: refreshError })
  }
  const html = renderToStaticMarkup(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={['/settings/notifications?tab=security']}>
        <AuthContext.Provider
          value={{
            user: signedIn(role),
            isLoading: false,
            error: null,
            logout: async () => {},
            refetch: () => {},
          }}
        >
          <SecurityNotificationsManagement />
        </AuthContext.Provider>
      </MemoryRouter>
    </QueryClientProvider>
  )
  client.clear()
  return html
}

test('without a provider the events stay listed under a callout that links to setup', () => {
  const html = render(
    response({
      configured: false,
      reason: 'No notification provider is configured',
      setup_path: '/settings/notifications/new',
    })
  )
  expect(html).toContain('Security notifications won&#x27;t reach anyone yet')
  expect(html).toContain('No notification provider is configured')
  expect(html).toContain('href="/settings/notifications/new"')
  expect(html).toContain('Add a notification provider')
  expect(html).toContain('Administrator created or promoted')
})

test('with a provider there is no onboarding callout', () => {
  const html = render(response())
  expect(html).not.toContain('reach anyone yet')
  expect(html).toContain('Administrator created or promoted')
})

test('the notification that reports setting changes is always on and its switch is disabled', () => {
  const html = render(response())
  expect(html).toContain('Always on')
  const switches = html.match(/<button[^>]*role="switch"[^>]*>/g) ?? []
  expect(switches).toHaveLength(2)
  expect(switches[0]).not.toContain('disabled=""')
  expect(switches[1]).toContain('disabled=""')
})

test('a non-administrator sees the events, cannot toggle them and is told why', () => {
  const html = render(response(), 'reader')
  expect(html).toContain(
    'Only administrators can turn security notifications on or off'
  )
  const switches = html.match(/<button[^>]*role="switch"[^>]*>/g) ?? []
  expect(switches.every((element) => element.includes('disabled=""'))).toBe(
    true
  )
})

test('routes without a matching severity link to routes, not to a new provider', () => {
  expect(
    securityNotificationsGap(
      response({
        configured: false,
        reason: 'No route delivers critical notifications',
        setup_path: '/settings/notifications?tab=routes',
      })
    )
  ).toEqual({
    title: "Security notifications won't reach anyone yet",
    reason: 'No route delivers critical notifications',
    setupPath: '/settings/notifications?tab=routes',
    addsProvider: false,
  })
  expect(securityNotificationsGap(response())).toBeNull()
})

test('a severity without a route is reported as partial, not as no delivery at all', () => {
  const delivery = (severity: string, configured: boolean) => ({
    severity,
    configured,
    provider_count: configured ? 1 : 0,
    cloud_delivery: false,
    reason: configured ? null : `No route delivers ${severity} notifications`,
    setup_path: configured ? null : '/settings/notifications?tab=routes',
  })
  const html = render(
    response({
      configured: false,
      reason: 'No route delivers warning notifications',
      setup_path: '/settings/notifications?tab=routes',
      delivery: [delivery('critical', true), delivery('warning', false)],
    })
  )
  expect(html).toContain('Some security notifications have no destination')
  expect(html).not.toContain('reach anyone yet')
})

test('a failed refresh keeps the switches and says the list may be out of date', () => {
  const html = render(response(), 'admin', new Error('network down'))
  expect(html).toContain('Administrator created or promoted')
  const switches = html.match(/<button[^>]*role="switch"[^>]*>/g) ?? []
  expect(switches).toHaveLength(2)
  expect(html).toContain('Showing last-known data')
})

test('a refresh refused for lack of access shows only the access-denied view, even with cached switches', () => {
  for (const [status, title] of [
    [401, 'Unauthorized'],
    [403, 'Forbidden'],
  ] as const) {
    // The generated client throws the Problem Details body.
    const refused = Object.assign(new Error(title), {
      title,
      status,
      detail: 'Requires notifications:read permission',
    })
    const html = render(response(), 'admin', refused)
    expect(html).toContain('data-read-failure="forbidden"')
    expect(html).not.toContain('role="switch"')
    expect(html).not.toContain('Administrator created or promoted')
  }
})

test('lost notifications are summarised, and nothing is shown when none were lost', () => {
  expect(securityNotificationLosses(response())).toBeNull()
  expect(
    securityNotificationLosses(
      response({ dropped_events: 3, failed_events: 1 })
    )
  ).toBe(
    'Since the server started: 3 dropped before reaching the notifier (queue full or notifier stopped), 1 failed with an error. The audit log still records every event.'
  )
})
