// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, it } from 'bun:test'
import { QueryClient } from '@tanstack/react-query'
import { getTelemetrySettingsQueryKey } from '@/api/client/@tanstack/react-query.gen'
import type {
  TelemetryEventInfo,
  TelemetryPropertyInfo,
  TelemetryStatusResponse,
} from '@/api/client/types.gen'
import {
  cacheSavedTelemetryPreference,
  describePropertyValues,
  EVENT_PROPERTY_FILTERING,
  eventsSectionDescription,
  groupTelemetryEvents,
  summarizeEventProperties,
  summarizeTelemetryState,
  telemetryToggleState,
} from './telemetry-settings'

const base = {
  enabled: true,
  source: 'default' as const,
  env_var: 'TEMPS_TELEMETRY',
  default_enabled: true,
  can_manage: true,
  admin_preference: null,
}

describe('summarizeTelemetryState', () => {
  it('explains the default', () => {
    const summary = summarizeTelemetryState(base)
    expect(summary.tone).toBe('ok')
    expect(summary.label).toBe('Sending')
    expect(summary.reason).toContain('On by default')
  })

  it('names the environment variable when it forces telemetry off', () => {
    const summary = summarizeTelemetryState({
      ...base,
      enabled: false,
      source: 'environment',
    })
    expect(summary.tone).toBe('idle')
    expect(summary.label).toBe('Off')
    expect(summary.reason).toContain('TEMPS_TELEMETRY')
    expect(summary.reason).toContain('overrides')
  })

  it('names the private server setting when it stops telemetry', () => {
    const summary = summarizeTelemetryState({
      ...base,
      enabled: false,
      source: 'private_server',
    })
    expect(summary.tone).toBe('idle')
    expect(summary.label).toBe('Off')
    expect(summary.reason).toContain('private server')
    expect(summary.reason).toContain('Outgoing connections')
  })

  it('attributes an admin choice in both directions', () => {
    expect(
      summarizeTelemetryState({
        ...base,
        enabled: false,
        source: 'admin_setting',
      }).reason
    ).toContain('turned telemetry off')
    expect(
      summarizeTelemetryState({ ...base, source: 'admin_setting' }).reason
    ).toContain('turned telemetry on')
  })

  it('reports an unavailable reporter as a warning, not as off', () => {
    const summary = summarizeTelemetryState({
      ...base,
      enabled: false,
      source: 'unavailable',
    })
    expect(summary.tone).toBe('warn')
    expect(summary.label).toBe('Unavailable')
  })
})

describe('telemetryToggleState', () => {
  it('lets an admin change it', () => {
    expect(telemetryToggleState(base, false)).toEqual({
      checked: true,
      disabled: false,
      disabledReason: null,
    })
  })

  it('blocks duplicate submissions while saving', () => {
    expect(telemetryToggleState(base, true).disabled).toBe(true)
  })

  it('can save an opt-out while the host override keeps reporting off', () => {
    const toggle = telemetryToggleState(
      {
        ...base,
        enabled: false,
        source: 'environment',
        admin_preference: false,
      },
      false
    )
    expect(toggle.checked).toBe(false)
    expect(toggle.disabled).toBe(false)
  })

  it('is read-only for users who cannot manage it', () => {
    const toggle = telemetryToggleState({ ...base, can_manage: false }, false)
    expect(toggle.checked).toBe(true)
    expect(toggle.disabled).toBe(true)
    expect(toggle.disabledReason).toContain('instance admins')
  })

  it('can save a preference while the reporter is unavailable', () => {
    expect(
      telemetryToggleState(
        { ...base, enabled: false, source: 'unavailable' },
        false
      ).disabled
    ).toBe(false)
  })
})

function event(
  name: string,
  category: TelemetryEventInfo['category'],
  properties: TelemetryEventInfo['properties'] = null
): TelemetryEventInfo {
  return { name, label: name.replace(/_/g, ' '), category, properties }
}

describe('event properties', () => {
  it('lists the allowed labels of enums and bands, and the kind otherwise', () => {
    const backend: TelemetryPropertyInfo = {
      key: 'backend',
      kind: 'enum',
      values: ['docker', 'firecracker'],
      description: 'Isolation backend',
    }
    expect(describePropertyValues(backend)).toBe('docker, firecracker')
    expect(
      describePropertyValues({ ...backend, kind: 'boolean', values: [] })
    ).toBe('true or false')
    expect(
      describePropertyValues({ ...backend, kind: 'count', values: [] })
    ).toBe('a number')
  })

  it('tells an uncatalogued event apart from one with no properties', () => {
    expect(
      summarizeEventProperties(event('deploy_failed', 'deployments'))
    ).toBe('Properties not listed yet')
    expect(
      summarizeEventProperties(event('first_project_created', 'projects', []))
    ).toBe('No properties')
    expect(
      summarizeEventProperties(
        event('dns_provider_added', 'domains', [
          {
            key: 'provider',
            kind: 'enum',
            values: ['manual'],
            description: '',
          },
          {
            key: 'record_scope',
            kind: 'enum',
            values: ['scoped'],
            description: '',
          },
        ])
      )
    ).toBe('provider, record_scope')
  })
})

describe('groupTelemetryEvents', () => {
  it('groups by category in a stable order and keeps every event', () => {
    const events = [
      event('error_summary', 'health'),
      event('deploy_succeeded', 'deployments'),
      event('sandbox_created', 'sandboxes'),
      event('instance_heartbeat', 'instance'),
      event('deploy_failed', 'deployments'),
    ]
    const groups = groupTelemetryEvents(events)
    expect(groups.map((g) => g.category)).toEqual([
      'instance',
      'deployments',
      'sandboxes',
      'health',
    ])
    expect(groups[1].events.map((e) => e.name)).toEqual([
      'deploy_succeeded',
      'deploy_failed',
    ])
    expect(groups[1].label).toBe('Deployments')
    expect(groups[2].label).toBe('Sandboxes')
    expect(groups.flatMap((g) => g.events)).toHaveLength(events.length)
  })

  it('returns nothing for an empty catalog', () => {
    expect(groupTelemetryEvents([])).toEqual([])
  })
})

it('an older status request cannot overwrite an acknowledged saved opt-out', async () => {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  })
  const queryKey = getTelemetrySettingsQueryKey()
  const oldStatus: TelemetryStatusResponse = {
    ...base,
    env_opted_out: false,
    events: [],
    privacy_doc_url: 'https://temps.sh/privacy',
  }
  const saved: TelemetryStatusResponse = {
    ...oldStatus,
    enabled: false,
    admin_preference: false,
    source: 'admin_setting',
  }
  let resolve!: (status: TelemetryStatusResponse) => void
  const request = queryClient
    .fetchQuery({
      queryKey,
      queryFn: () =>
        new Promise<TelemetryStatusResponse>((done) => {
          resolve = done
        }),
    })
    .catch(() => undefined)
  await cacheSavedTelemetryPreference(queryClient, saved)
  resolve(oldStatus)
  await request
  await Promise.resolve()
  expect(
    queryClient.getQueryData<TelemetryStatusResponse>([...queryKey])
  ).toEqual(saved)
  queryClient.clear()
})

describe('eventsSectionDescription', () => {
  it('is one short line with the event count, leaving filtering to the body', () => {
    const description = eventsSectionDescription(42)
    expect(description).toBe(
      'The 42 event types this version of Temps can send.'
    )
    expect(description.split('. ').length).toBe(1)
    expect(description).not.toContain('removed')
    expect(EVENT_PROPERTY_FILTERING).toContain(
      'any other property is removed first'
    )
    // Older events lose every blocklisted key, not only identifying ones.
    expect(EVENT_PROPERTY_FILTERING).toContain('fixed blocklist')
    expect(EVENT_PROPERTY_FILTERING).toContain('error and message')
    expect(EVENT_PROPERTY_FILTERING).not.toContain('only have identifying keys')
  })
})
