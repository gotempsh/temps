// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { MemoryRouter } from 'react-router'
import { getSecurityNotificationsOptions } from '@/api/client/@tanstack/react-query.gen'
import type {
  SecurityNotificationDestinationResponse,
  SecurityNotificationsResponse,
  UserResponse,
} from '@/api/client/types.gen'
import { AuthContext } from '@/contexts/AuthContext-shared'
import { SecurityNotificationsManagement } from './SecurityNotificationsManagement'
import {
  approvedMessage,
  securityNotificationLosses,
  securityNotificationsGap,
} from './security-notifications'

const key = getSecurityNotificationsOptions().queryKey

function destination(
  overrides: Partial<SecurityNotificationDestinationResponse> = {}
): SecurityNotificationDestinationResponse {
  return {
    key: 'provider:3',
    provider_id: 3,
    name: 'Security contacts',
    destination_type: 'email',
    enabled: true,
    approved: true,
    ...overrides,
  }
}

function switches(html: string): string[] {
  return html.match(/<button[^>]*role="switch"[^>]*>/g) ?? []
}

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
    destinations: [destination()],
    dropped_events: 0,
    undelivered_events: 0,
    partly_delivered_events: 0,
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
      destinations: [],
    })
  )
  expect(html).toContain('No notification provider yet')
  expect(html).toContain('Security notifications won&#x27;t reach anyone yet')
  expect(html).toContain('No notification provider is configured')
  expect(html).toContain('href="/settings/notifications/new"')
  expect(html).toContain('Add a provider')
  expect(html).toContain('Administrator created or promoted')
})

test('the page says what is lost in a restart and links to the audit log', () => {
  const html = render(response())
  expect(html).toContain('during a restart or a long outage is lost')
  expect(html).toContain('href="/audit-logs"')
})

test('with a provider there is no onboarding callout', () => {
  const html = render(response())
  expect(html).not.toContain('reach anyone yet')
  expect(html).toContain('Administrator created or promoted')
})

test('the notification that reports setting changes is always on and its switch is disabled', () => {
  const html = render(response())
  expect(html).toContain('Always on')
  const [, granted, settingsChanged] = switches(html)
  expect(granted).not.toContain('disabled=""')
  expect(settingsChanged).toContain('disabled=""')
})

test('a non-administrator sees the events, cannot toggle them and is told why', () => {
  const html = render(response(), 'reader')
  expect(html).toContain(
    'Only administrators can change security notifications'
  )
  expect(switches(html)).toHaveLength(3)
  expect(
    switches(html).every((element) => element.includes('disabled=""'))
  ).toBe(true)
})

test('with providers but none approved the callout points at the list, not at a new provider', () => {
  const data = response({
    configured: false,
    reason: 'No destination is approved to receive security notifications',
    setup_path: '/settings/notifications?tab=security',
    destinations: [destination({ approved: false })],
  })
  expect(securityNotificationsGap(data)).toEqual({
    title: "Security notifications won't reach anyone yet",
    reason: 'No destination is approved to receive security notifications',
    setupPath: '/settings/notifications?tab=security',
    action: null,
  })
  expect(securityNotificationsGap(response())).toBeNull()

  const html = render(data)
  expect(html).toContain('Choose who receives them below.')
  expect(html).not.toContain('Add a provider')
  const [contacts] = switches(html)
  expect(contacts).toContain(
    'aria-label="Send security notifications to Security contacts"'
  )
  expect(contacts).toContain('aria-checked="false"')
  expect(contacts).not.toContain('disabled=""')
})

test('when every approved destination is off the callout links to turning it on', () => {
  for (const [setupPath, label, then] of [
    ['/settings/notifications', 'Enable a provider', ' approved below.'],
    [
      '/settings/cloud',
      'Connect Temps Cloud',
      ' and turn on its notifications.',
    ],
  ]) {
    expect(label.split(' ').length).toBeLessThanOrEqual(3)
    const html = render(
      response({
        configured: false,
        reason:
          'Every destination approved for security notifications is disabled or not connected',
        setup_path: setupPath,
        destinations: [destination({ enabled: false })],
      })
    )
    expect(html).toContain(`href="${setupPath}"`)
    expect(html).toContain(`>${label}</a>${then}`)
    expect(html).not.toContain('Choose who receives them below.')
    expect(html).not.toContain('Add a provider')
  }
})

test('approving a disabled destination does not claim that it receives anything', () => {
  expect(approvedMessage(destination())).toBe(
    'Security contacts receives security notifications'
  )
  expect(approvedMessage(destination({ enabled: false }))).toBe(
    'Security contacts is approved. Enable it to receive security notifications.'
  )
  expect(
    approvedMessage(
      destination({
        name: 'Temps Cloud',
        destination_type: 'cloud',
        enabled: false,
      })
    )
  ).toBe(
    'Temps Cloud is approved. Connect it and turn on its notifications to receive security notifications.'
  )
})

test('each destination shows whether it receives them and whether it is disabled', () => {
  const html = render(
    response({
      destinations: [
        destination(),
        destination({
          key: 'provider:4',
          provider_id: 4,
          name: 'Team channel',
          destination_type: 'slack',
          enabled: false,
          approved: false,
        }),
        destination({
          key: 'temps_cloud',
          provider_id: null,
          name: 'Temps Cloud',
          destination_type: 'cloud',
          approved: false,
        }),
      ],
    })
  )
  const [contacts, team, cloud] = switches(html)
  expect(contacts).toContain(
    'aria-label="Stop sending security notifications to Security contacts"'
  )
  expect(contacts).toContain('aria-checked="true"')
  expect(team).toContain('aria-checked="false"')
  expect(cloud).toContain('to Temps Cloud"')
  expect(html.match(/>Disabled</g)).toHaveLength(1)
})

test('a failed refresh keeps the switches and says the list may be out of date', () => {
  const html = render(response(), 'admin', new Error('network down'))
  expect(html).toContain('Administrator created or promoted')
  expect(switches(html)).toHaveLength(3)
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
      response({
        dropped_events: 3,
        partly_delivered_events: 2,
        failed_events: 1,
      })
    )
  ).toBe(
    'Since the server started: 3 dropped before reaching the notifier (queue full or notifier stopped), 2 did not reach every approved destination or recipient, 1 failed with an error. Check the audit log for them.'
  )
})
