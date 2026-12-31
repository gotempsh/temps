// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type {
  SecurityNotificationDestinationResponse,
  SecurityNotificationEventResponse,
  SecurityNotificationsResponse,
} from '../../api/types.gen.js'
import {
  buildDestinationsRequest,
  buildToggleRequest,
  describeCoverage,
  describeDisabled,
  describeLosses,
  describeSetup,
} from './index.js'

function event(key: string, canBeTurnedOff = true): SecurityNotificationEventResponse {
  return {
    key,
    label: key,
    description: '',
    enabled: true,
    severity: 'critical',
    can_be_turned_off: canBeTurnedOff,
  }
}

const EVENTS = [
  event('administrator_granted'),
  event('worker_node_enrolled'),
  event('security_notification_settings_changed', false),
]

const DESTINATIONS: SecurityNotificationDestinationResponse[] = [
  {
    key: 'provider:3',
    provider_id: 3,
    name: 'Security contacts',
    destination_type: 'email',
    enabled: true,
    approved: false,
  },
  { key: 'temps_cloud', name: 'Temps Cloud', destination_type: 'cloud', enabled: true, approved: false },
]

function settings(overrides: Partial<SecurityNotificationsResponse> = {}): SecurityNotificationsResponse {
  return {
    configured: true,
    destinations: DESTINATIONS,
    events: EVENTS,
    dropped_events: 0,
    failed_events: 0,
    undelivered_events: 0,
    partly_delivered_events: 0,
    queue_capacity: 256,
    remembered_networks_per_account: 16,
    ...overrides,
  }
}

describe('buildToggleRequest', () => {
  test('lists each named key once with the requested state', () => {
    expect(buildToggleRequest(['administrator_granted', 'administrator_granted', 'worker_node_enrolled'], false, EVENTS)).toEqual({
      events: [
        { key: 'administrator_granted', enabled: false },
        { key: 'worker_node_enrolled', enabled: false },
      ],
    })
  })

  test('rejects a key the server did not list, naming the available ones', () => {
    expect(() => buildToggleRequest(['not_a_key'], true, EVENTS)).toThrow(
      /Unknown security notification key\(s\): not_a_key\. Available: administrator_granted/,
    )
  })

  test('refuses to turn off an always-on notification', () => {
    expect(() => buildToggleRequest(['security_notification_settings_changed'], false, EVENTS)).toThrow(/cannot be turned off/)
  })

  test('allows turning an always-on notification on', () => {
    expect(buildToggleRequest(['security_notification_settings_changed'], true, EVENTS).events).toEqual([
      { key: 'security_notification_settings_changed', enabled: true },
    ])
  })

  test('requires at least one key', () => {
    expect(() => buildToggleRequest([], true, EVENTS)).toThrow(/at least one/)
  })
})

describe('buildDestinationsRequest', () => {
  test('lists each named destination once with the requested state, and no event', () => {
    expect(buildDestinationsRequest(['provider:3', 'provider:3', 'temps_cloud'], true, DESTINATIONS)).toEqual({
      destinations: [
        { key: 'provider:3', approved: true },
        { key: 'temps_cloud', approved: true },
      ],
    })
    expect(buildDestinationsRequest(['provider:3'], false, DESTINATIONS)).toEqual({
      destinations: [{ key: 'provider:3', approved: false }],
    })
  })

  test('rejects a destination the server did not list, naming the available ones', () => {
    expect(() => buildDestinationsRequest(['provider:9'], true, DESTINATIONS)).toThrow(
      'Unknown destination key(s): provider:9. Available: provider:3, temps_cloud',
    )
  })

  test('says what is missing when there is no destination, and requires a key', () => {
    expect(() => buildDestinationsRequest(['provider:3'], true, [])).toThrow(/No notification provider is configured/)
    expect(() => buildDestinationsRequest([], true, DESTINATIONS)).toThrow(/at least one/)
  })
})

describe('describeSetup', () => {
  const disabled = DESTINATIONS.map((destination) => ({ ...destination, enabled: false }))

  test('points at the step that is missing', () => {
    expect(describeSetup(settings({ destinations: [], setup_path: '/settings/notifications/new' }))).toBe(
      'Add a notification provider in the console: /settings/notifications/new',
    )
    expect(describeSetup(settings({ destinations: disabled, setup_path: '/settings/notifications' }))).toBe(
      'Enable or connect a destination in the console: /settings/notifications',
    )
    expect(describeSetup(settings())).toContain('approve <destination>')
  })
})

describe('describeDisabled', () => {
  test('names the approved destinations that are off, and only those', () => {
    const [contacts, cloud] = DESTINATIONS
    const destinations = [{ ...contacts!, enabled: false }, { ...cloud!, enabled: false }]
    expect(describeDisabled([{ key: 'provider:3' }], destinations)).toBe(
      'Disabled or not connected, so nothing is sent there until it is turned on: provider:3',
    )
    expect(describeDisabled([{ key: 'provider:3' }], DESTINATIONS)).toBeNull()
  })
})

describe('describeCoverage', () => {
  test('shows what the server says a notification covers and leaves out', () => {
    const description =
      'An API key with an administrator role is created. Not covered, and not in the audit log: a key created with a command on the server itself, such as temps api-key.'
    expect(describeCoverage({ description: `  ${description}\n` })).toBe(description)
  })

  test('prints nothing for a notification without a description', () => {
    expect(describeCoverage({ description: '  ' })).toBeNull()
  })
})

describe('describeLosses', () => {
  test('is null when nothing was lost', () => {
    expect(describeLosses(settings())).toBeNull()
  })

  test('names drops with the queue bound, failures and undelivered events', () => {
    expect(describeLosses(settings({ dropped_events: 3, failed_events: 1, undelivered_events: 2, partly_delivered_events: 4 }))).toBe(
      'Since the server started: 3 dropped before reaching the notifier (queue of 256 full, or notifier stopped), 1 failed, 2 accepted by no destination, 4 not accepted by every approved destination or recipient',
    )
  })
})
