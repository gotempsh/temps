// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { renderToStaticMarkup } from 'react-dom/server'
import { MemoryRouter } from 'react-router'
import type { NotificationDeliveryCoverageResponse } from '@/api/client/types.gen'
import { CoverageMessage } from './NotificationCoverageNotice'
import {
  coverageQuery,
  environmentsToCheck,
  MAX_ENVIRONMENT_COVERAGE_CHECKS,
} from './notificationRouteUtils'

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

  test('keeps the reason and the sentence after it apart', () => {
    expect(render(base)).toContain(
      'No notification provider is configured. Providers and routes apply to all projects. '
    )
    expect(render(base, true)).toContain(
      'No notification provider is configured. No route forwards this project and kind of alert. '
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
  const reaching = (
    provider_ids: number[]
  ): NotificationDeliveryCoverageResponse => ({
    ...base,
    configured: provider_ids.length > 0,
    route_ids: provider_ids.length > 0 ? [1] : [],
    provider_ids,
    reason: provider_ids.length > 0 ? null : base.reason,
    setup_path: provider_ids.length > 0 ? null : base.setup_path,
  })
  const renderEvery = (
    union: number[],
    environments: { name: string; providers: number[] }[],
    noEnvironment: number[]
  ) =>
    renderToStaticMarkup(
      <MemoryRouter>
        <CoverageMessage
          coverage={reaching(union)}
          everyEnvironment={reaching(noEnvironment)}
          environments={environments.map((env) => ({
            name: env.name,
            coverage: reaching(env.providers),
          }))}
          returnTo="/projects/demo/errors/alert-rules/new"
          scoped
        />
      </MemoryRouter>
    )

  test('reports each environment its own destinations, never their sum', () => {
    // Staging and production each route to their own provider.
    const html = renderEvery(
      [2, 3],
      [
        { name: 'production', providers: [2] },
        { name: 'staging', providers: [3] },
      ],
      []
    )
    expect(html).not.toContain('2 providers')
    expect(html).toContain('production</span>: 1 provider')
    expect(html).toContain('staging</span>: 1 provider')
    expect(html).toContain('No environment</span>: no one')
    expect(html).toContain('Only some environments notify anyone')
  })

  test('lists the environments without a warning when each reaches someone', () => {
    const html = renderEvery(
      [2, 3],
      [
        { name: 'production', providers: [2, 3] },
        { name: 'staging', providers: [3] },
      ],
      [3]
    )
    expect(html).not.toContain('Only some environments')
    expect(html).toContain('production</span>: 2 providers')
    expect(html).toContain('staging</span>: 1 provider')
  })

  test('keeps one message when every environment reaches the same providers', () => {
    const html = renderEvery(
      [2],
      [
        { name: 'production', providers: [2] },
        { name: 'staging', providers: [2] },
      ],
      [2]
    )
    expect(html).toContain(
      'Error notifications go to 1 provider from every environment'
    )
    expect(html).not.toContain('production')
  })

  test('names the environments it did not check instead of claiming every one', () => {
    const html = renderToStaticMarkup(
      <MemoryRouter>
        <CoverageMessage
          coverage={reaching([2])}
          everyEnvironment={reaching([2])}
          environments={[{ name: 'production', coverage: reaching([2]) }]}
          uncheckedEnvironments={3}
          returnTo="/projects/demo/errors/alert-rules/new"
          scoped
        />
      </MemoryRouter>
    )
    expect(html).not.toContain('from every environment')
    expect(html).toContain('production</span>: 1 provider')
    expect(html).toContain('3 more environments were not checked')
  })
})

describe('environmentsToCheck', () => {
  test('asks about at most the cap, and counts the rest', () => {
    const environments = Array.from({ length: 25 }, (_, id) => ({ id }))
    const { checked, unchecked } = environmentsToCheck(environments)
    expect(checked).toHaveLength(MAX_ENVIRONMENT_COVERAGE_CHECKS)
    expect(checked[0]).toEqual({ id: 0 })
    expect(unchecked).toBe(25 - MAX_ENVIRONMENT_COVERAGE_CHECKS)
  })

  test('checks every environment of a small project', () => {
    expect(environmentsToCheck([{ id: 1 }, { id: 2 }])).toEqual({
      checked: [{ id: 1 }, { id: 2 }],
      unchecked: 0,
    })
  })
})
