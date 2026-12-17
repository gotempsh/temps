// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import type { NotificationProviderResponse } from '@/api/client/types.gen'
import { describe, expect, it } from 'bun:test'
import {
  configuredSlackChannel,
  routeProjectsLabel,
  routeCreateBody,
  routeUpdateBody,
  routeSourcesLabel,
  severityRangeLabel,
  toggleRouteEnvironment,
  toggleRouteProject,
  toggleSource,
} from './notificationRouteUtils'

const provider = (
  providerType: string,
  config: unknown
): NotificationProviderResponse => ({
  id: 1,
  name: 'Destination',
  provider_type: providerType,
  config,
  enabled: true,
  created_at: '1970-01-01T00:00:00Z',
  updated_at: '1970-01-01T00:00:00Z',
})

describe('notification route presentation', () => {
  it('describes default, exact, bounded, and threshold severity ranges', () => {
    expect(severityRangeLabel('debug', 'emergency')).toBe('All severities')
    expect(severityRangeLabel('warning', 'warning')).toBe('Warning only')
    expect(severityRangeLabel('warning', 'error')).toBe('Warning through Error')
    expect(severityRangeLabel('critical', 'emergency')).toBe(
      'Critical and above'
    )
  })

  it('uses a configured Slack channel only for Slack providers', () => {
    expect(
      configuredSlackChannel(provider('slack', { channel: ' #ops ' }))
    ).toBe('#ops')
    expect(configuredSlackChannel(provider('email', { channel: '#ops' }))).toBe(
      undefined
    )
    expect(configuredSlackChannel(provider('slack', { channel: null }))).toBe(
      undefined
    )
  })

  it('describes a route project filter, including one whose projects are gone', () => {
    const name = (id: number) => `project-${id}`
    expect(routeProjectsLabel(false, [], name)).toBe('All projects')
    expect(routeProjectsLabel(true, [], name)).toBe('No projects left')
    expect(
      routeProjectsLabel(
        true,
        [{ project_id: 1 }, { project_id: 2, environment_id: 5 }],
        name
      )
    ).toBe('project-1, project-2')
    expect(
      routeProjectsLabel(
        true,
        [
          { project_id: 1 },
          { project_id: 2 },
          { project_id: 3 },
          { project_id: 4 },
        ],
        name
      )
    ).toBe('project-1, project-2 +2')
  })

  it('describes a route source filter', () => {
    expect(routeSourcesLabel([])).toBe('All notification types')
    expect(routeSourcesLabel(['uptime', 'cron_monitor'])).toBe(
      'Uptime, Cron monitors'
    )
  })

  it('toggles sources without duplicates', () => {
    expect(toggleSource(['uptime'], 'uptime', true)).toEqual(['uptime'])
    expect(toggleSource(['uptime'], 'platform', true)).toEqual([
      'uptime',
      'platform',
    ])
    expect(toggleSource(['uptime', 'platform'], 'uptime', false)).toEqual([
      'platform',
    ])
  })

  it('selects a whole project and narrows it to environments', () => {
    const selected = toggleRouteProject([], 1, true)
    expect(selected).toEqual([{ project_id: 1 }])
    const narrowed = toggleRouteEnvironment(selected, 1, 10, true)
    expect(narrowed).toEqual([{ project_id: 1, environment_id: 10 }])
    const two = toggleRouteEnvironment(narrowed, 1, 11, true)
    expect(two).toEqual([
      { project_id: 1, environment_id: 10 },
      { project_id: 1, environment_id: 11 },
    ])
    expect(toggleRouteEnvironment(narrowed, 1, 10, false)).toEqual([
      { project_id: 1 },
    ])
    expect(toggleRouteProject(two, 1, false)).toEqual([])
  })

  it('updates a route without its filters unless they changed', () => {
    const saved = {
      name: 'Shop alerts',
      enabled: true,
      min_severity: 'debug',
      max_severity: 'emergency',
      provider_ids: [1],
      project_filter: true,
      projects: [],
      sources: ['uptime'],
    }
    // A route whose projects were all deleted keeps its filter when only the name changes.
    expect(routeUpdateBody(saved, { ...saved, name: 'Renamed' })).toEqual({
      name: 'Renamed',
      enabled: true,
      min_severity: 'debug',
      max_severity: 'emergency',
      provider_ids: [1],
    })
    const narrowed = {
      ...saved,
      projects: [{ project_id: 2, environment_id: 20 }, { project_id: 1 }],
      sources: ['uptime', 'platform'],
      project_filter: true,
    }
    expect(
      routeUpdateBody(narrowed, {
        ...narrowed,
        projects: [{ project_id: 1 }, { project_id: 2, environment_id: 20 }],
        sources: ['platform', 'uptime'],
        enabled: false,
      })
    ).not.toHaveProperty('projects')
    expect(
      routeUpdateBody(narrowed, {
        ...narrowed,
        projects: [],
        project_filter: false,
        sources: [],
      })
    ).toMatchObject({ projects: [], sources: [] })
  })

  it('lifts the filter of a route whose projects were deleted when every project is chosen', () => {
    const deleted = {
      name: 'Shop alerts',
      provider_ids: [1],
      project_filter: true,
      projects: [],
      sources: [],
    }
    // Selecting a project and deselecting it again ends on the same empty list, but not the same filter.
    const reselected = { ...deleted, projects: [], project_filter: false }
    expect(routeUpdateBody(deleted, reselected)).toEqual({
      name: 'Shop alerts',
      provider_ids: [1],
      projects: [],
    })
    expect(routeUpdateBody(deleted, { ...deleted, name: 'Renamed' })).toEqual({
      name: 'Renamed',
      provider_ids: [1],
    })
  })

  it('creates a route without the draft-only filter state', () => {
    expect(
      routeCreateBody({
        name: 'Shop alerts',
        project_filter: true,
        projects: [{ project_id: 1 }],
        sources: [],
      })
    ).toEqual({
      name: 'Shop alerts',
      projects: [{ project_id: 1 }],
      sources: [],
    })
  })
})
