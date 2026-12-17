// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import type { NotificationDeliveryCoverageResponse } from '@/api/client/types.gen'
import { CoverageMessage } from './NotificationCoverageNotice'
import { coverageQuery } from './notificationRouteUtils'

function render(
  coverage: NotificationDeliveryCoverageResponse,
  scoped = false
) {
  return renderToStaticMarkup(
    <MemoryRouter>
      <CoverageMessage
        coverage={coverage}
        returnTo="/projects/demo/errors/alert-rules/new"
        scoped={scoped}
      />
    </MemoryRouter>
  )
}

const base: NotificationDeliveryCoverageResponse = {
  severity: 'error',
  configured: false,
  route_ids: [],
  provider_ids: [],
  cloud_delivery: false,
  reason: 'No notification provider is configured',
  setup_path: '/settings/notifications/new',
}

function hrefs(html: string): URL[] {
  return [...html.matchAll(/href="([^"]+)"/g)].map(
    (match) => new URL(match[1].replace(/&amp;/g, '&'), 'https://temps.invalid')
  )
}

describe('CoverageMessage', () => {
  test('warns and links to add a provider that returns to the form', () => {
    const html = render(base)
    expect(html).toContain('This rule won&#x27;t notify anyone yet')
    expect(html).toContain('No notification provider is configured')
    const [link] = hrefs(html)
    expect(link.pathname).toBe('/settings/notifications/new')
    expect(link.searchParams.get('returnTo')).toBe(
      '/projects/demo/errors/alert-rules/new'
    )
  })

  test('points at routes when providers exist but none match', () => {
    const html = render({
      ...base,
      reason:
        'No enabled notification route sends error notifications to an enabled provider',
      setup_path: '/settings/notifications?tab=routes',
    })
    expect(html).toContain('Review routes')
    const [link] = hrefs(html)
    expect(link.searchParams.get('tab')).toBe('routes')
    expect(link.searchParams.get('returnTo')).toBe(
      '/projects/demo/errors/alert-rules/new'
    )
  })

  test('confirms delivery and states the all-projects scope', () => {
    const html = render({
      ...base,
      configured: true,
      route_ids: [1],
      provider_ids: [2, 3],
      reason: null,
      setup_path: null,
    })
    expect(html).not.toContain('notify anyone yet')
    expect(html).toContain('Error notifications go to 2 providers')
    expect(html).toContain('(all projects)')
  })

  test('a rule scoped to its project says so instead of all projects', () => {
    const configured = {
      ...base,
      configured: true,
      route_ids: [1],
      provider_ids: [2],
      reason: null,
      setup_path: null,
    }
    const html = render(configured, true)
    expect(html).toContain('for this project')
    expect(html).not.toContain('(all projects)')
    expect(render(base, true)).not.toContain('apply to all projects')
  })
})

describe('coverageQuery', () => {
  test("asks about the rule's own project and source", () => {
    expect(
      coverageQuery({
        severity: 'error',
        projectId: 7,
        source: 'error_tracking',
      })
    ).toEqual({ severity: 'error', project_id: 7, source: 'error_tracking' })
  })

  test('asks about notifications without an environment', () => {
    expect(
      coverageQuery({
        severity: 'critical',
        projectId: 7,
        environment: 'none',
        source: 'metric_alert',
      })
    ).toEqual({
      severity: 'critical',
      project_id: 7,
      without_environment: true,
      source: 'metric_alert',
    })
  })

  test("asks about the rule's environment filter", () => {
    expect(
      coverageQuery({ severity: 'error', projectId: 7, environment: 3 })
    ).toEqual({ severity: 'error', project_id: 7, environment_id: 3 })
    expect(coverageQuery({ severity: 'error', environment: 3 })).toEqual({
      severity: 'error',
    })
  })

  test('leaves out what the form does not know', () => {
    expect(coverageQuery({ severity: 'warning' })).toEqual({
      severity: 'warning',
    })
  })
})

describe('CoverageMessage for a rule watching every environment', () => {
  const staging: NotificationDeliveryCoverageResponse = {
    ...base,
    configured: true,
    route_ids: [1],
    provider_ids: [2],
    reason: null,
    setup_path: null,
  }
  const renderEvery = (every: NotificationDeliveryCoverageResponse) =>
    renderToStaticMarkup(
      <MemoryRouter>
        <CoverageMessage
          coverage={staging}
          everyEnvironment={every}
          returnTo="/projects/demo/errors/alert-rules/new"
          scoped
        />
      </MemoryRouter>
    )

  test('warns when only a route narrowed to one environment reaches anyone', () => {
    const html = renderEvery({
      ...base,
      reason:
        'No enabled notification route sends error notifications to an enabled provider',
    })
    expect(html).toContain('Only some environments notify anyone')
    expect(html).toContain('reach no one')
    expect(html).not.toContain('for this project.')
  })

  test('separates what every environment reaches from what some do', () => {
    const html = renderEvery({
      ...staging,
      provider_ids: [],
      cloud_delivery: true,
    })
    expect(html).toContain('Temps Cloud from every environment')
    expect(html).toContain('up to 1 provider')
  })

  test('keeps the plain message when every environment reaches the same providers', () => {
    const html = renderEvery(staging)
    expect(html).toContain('Error notifications go to 1 provider')
    expect(html).toContain('for this project.')
  })
})
