// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'

import {
  healthLabel,
  projectHealthIndicator,
  type ProjectHealthInput,
} from './project-card-health'

function summary(
  overrides: Partial<ProjectHealthInput> = {}
): ProjectHealthInput {
  return {
    status: 'healthy',
    total_requests: 1200,
    total_errors: 3,
    error_rate: 0.3,
    avg_response_time_ms: 42.4,
    ...overrides,
  }
}

describe('projectHealthIndicator', () => {
  test('reports a measured healthy project with its numbers', () => {
    const indicator = projectHealthIndicator({ health: summary() })

    expect(indicator.tone).toBe('healthy')
    expect(indicator.label).toBe('Healthy')
    expect(indicator.detail).toContain('1,200 requests')
    expect(indicator.detail).toContain('the last 24 hours')
    expect(indicator.detail).toContain('42 ms')
  })

  test('distinguishes degraded from down', () => {
    expect(
      projectHealthIndicator({
        health: summary({ status: 'degraded', error_rate: 22.5 }),
      })
    ).toMatchObject({ tone: 'degraded', label: 'Degraded' })

    expect(
      projectHealthIndicator({
        health: summary({ status: 'down', error_rate: 91.2 }),
      })
    ).toMatchObject({ tone: 'down', label: 'Down' })
  })

  test('treats the status page wording for healthy as healthy', () => {
    expect(
      projectHealthIndicator({ health: summary({ status: 'operational' }) })
    ).toMatchObject({ tone: 'healthy', label: 'Healthy' })
  })

  test('calls a project with no requests idle, never missing', () => {
    // The regression this guards: the backend reports "unknown" for a project
    // that received nothing, and the card used to render no indicator at all.
    const indicator = projectHealthIndicator({
      health: summary({
        status: 'unknown',
        total_requests: 0,
        total_errors: 0,
        error_rate: 0,
        avg_response_time_ms: 0,
      }),
    })

    expect(indicator.tone).toBe('idle')
    expect(indicator.label).toBe('No traffic')
    expect(indicator.detail).toContain('No user requests reached this service')
  })

  test('never reports an unreachable health service as idle', () => {
    const indicator = projectHealthIndicator({ error: true })

    expect(indicator.tone).toBe('unavailable')
    expect(indicator.label).toBe('Unavailable')
    expect(indicator.detail).toContain('proxy')
  })

  test('shows a pending state only while the first load is in flight', () => {
    expect(projectHealthIndicator({ loading: true })).toMatchObject({
      tone: 'pending',
      label: 'Checking…',
    })

    // A background refetch must not blank out health we already have.
    expect(
      projectHealthIndicator({ loading: true, health: summary() })
    ).toMatchObject({ tone: 'healthy', label: 'Healthy' })
  })

  test('says so when the summary omits the project entirely', () => {
    expect(projectHealthIndicator({})).toMatchObject({
      tone: 'unavailable',
      label: 'No health data',
    })
  })

  test('surfaces an unrecognized status instead of guessing', () => {
    const indicator = projectHealthIndicator({
      health: summary({ status: 'partial_outage' }),
    })

    expect(indicator.tone).toBe('unavailable')
    expect(indicator.label).toBe('Unknown')
    expect(indicator.detail).toContain('partial_outage')
    expect(indicator.detail).toContain('1,200 requests')
  })

  test('reports a healthy monitor for a project with no traffic', () => {
    // The reported bug: bridge-relayer had a production monitor sitting at 100%
    // uptime and still showed "unknown", because proxy health excludes Temps'
    // own monitor checks (is_system_request = FALSE) and no human had visited
    // in the default 1-hour window.
    const indicator = projectHealthIndicator({
      health: summary({
        status: 'unknown',
        total_requests: 0,
        total_errors: 0,
        error_rate: 0,
        avg_response_time_ms: 0,
      }),
      monitor: { status: 'operational' },
    })

    expect(indicator.tone).toBe('healthy')
    expect(indicator.label).toBe('Up')
    expect(indicator.detail).toContain('uptime monitor')
  })

  test('qualifies healthy uptime when request traffic is degraded', () => {
    const indicator = projectHealthIndicator({
      health: summary({
        status: 'degraded',
        total_requests: 150,
        total_errors: 20,
        error_rate: 13.3,
      }),
      monitor: { status: 'operational' },
    })

    expect(indicator).toMatchObject({
      tone: 'healthy',
      label: 'Up',
    })
    expect(indicator.label).not.toBe('Healthy')
  })

  test('lets the monitor answer when the traffic query failed entirely', () => {
    expect(
      projectHealthIndicator({ error: true, monitor: { status: 'down' } })
    ).toMatchObject({ tone: 'down', label: 'Down' })

    expect(
      projectHealthIndicator({
        loading: true,
        monitor: { status: 'degraded' },
      })
    ).toMatchObject({ tone: 'degraded', label: 'Uptime degraded' })
  })

  test('a failing monitor outranks quiet-but-clean traffic', () => {
    expect(
      projectHealthIndicator({
        health: summary({ status: 'healthy' }),
        monitor: { status: 'down' },
      })
    ).toMatchObject({ tone: 'down', label: 'Down' })
  })

  test('a never-deployed project is neutral, not down', () => {
    const indicator = projectHealthIndicator({
      health: summary({
        status: 'unknown',
        total_requests: 0,
        total_errors: 0,
        error_rate: 0,
        avg_response_time_ms: 0,
      }),
      monitor: { status: 'not_deployed' },
    })
    expect(indicator).toMatchObject({
      tone: 'idle',
      label: 'Not deployed yet',
    })
    expect(indicator.detail).toContain('first production deployment')
    expect(indicator.detail).not.toContain('failing')
  })

  test('a monitor with nothing to check is grey, never down', () => {
    const indicator = projectHealthIndicator({
      health: summary({ status: 'unknown', total_requests: 0 }),
      monitor: { status: 'no_address' },
    })
    expect(indicator).toMatchObject({ tone: 'idle', label: 'Nothing to check' })
    expect(indicator.detail).toContain('nobody can reach this environment yet')
  })

  test('a monitor that could not verify the application is neither up nor down', () => {
    const quiet = projectHealthIndicator({
      health: summary({ status: 'unknown', total_requests: 0 }),
      monitor: { status: 'unknown' },
    })
    expect(quiet.tone).toBe('idle')
    expect(quiet.label).toBe('Unverified')
    expect(quiet.detail).toContain('Open Monitors')

    // Real traffic is the better answer when there is some.
    const busy = projectHealthIndicator({
      health: summary(),
      monitor: { status: 'unknown' },
    })
    expect(busy.tone).toBe('healthy')
  })

  test('falls back to traffic when the project has no monitors', () => {
    expect(
      projectHealthIndicator({
        health: summary({ status: 'degraded', error_rate: 22.5 }),
        monitor: { status: 'no_monitors' },
      })
    ).toMatchObject({ tone: 'degraded', label: 'Degraded' })

    // No monitor and no traffic: still not "unknown", and it says what to do.
    const idle = projectHealthIndicator({
      health: summary({
        status: 'unknown',
        total_requests: 0,
        total_errors: 0,
        error_rate: 0,
        avg_response_time_ms: 0,
      }),
      monitor: { status: 'no_monitors' },
    })
    expect(idle).toMatchObject({ tone: 'idle', label: 'No traffic' })
    expect(idle.detail).toContain('Add an uptime monitor')
  })

  test('ignores a monitor status it does not recognise', () => {
    expect(
      projectHealthIndicator({
        health: summary({ status: 'healthy' }),
        monitor: { status: 'maintenance' },
      })
    ).toMatchObject({ tone: 'healthy', label: 'Healthy' })
  })

  test('describes a non-default window in the detail text', () => {
    expect(
      projectHealthIndicator({ health: summary(), windowHours: 1 }).detail
    ).toContain('the last hour')

    expect(
      projectHealthIndicator({ health: summary(), windowHours: 6 }).detail
    ).toContain('the last 6 hours')
  })
})

describe('worker runtime health', () => {
  test('fresh healthy worker is green without a public address', () => {
    expect(
      projectHealthIndicator({
        monitor: { status: 'no_address', runtime_status: 'healthy' },
      })
    ).toMatchObject({ tone: 'healthy', label: 'Healthy' })
  })
  test('failed worker is red with its short error', () => {
    expect(
      projectHealthIndicator({
        monitor: {
          status: 'no_address',
          runtime_status: 'unhealthy',
          runtime_reason: 'The worker received an unexpected HTTP status.',
        },
      })
    ).toMatchObject({
      tone: 'down',
      detail: 'The worker received an unexpected HTTP status.',
    })
  })
  test('unsupported or expired worker observation stays neutral', () => {
    expect(
      projectHealthIndicator({
        monitor: { status: 'no_address', runtime_status: 'unknown' },
      })
    ).toMatchObject({ tone: 'idle', label: 'Health unknown' })
  })
  test('a background worker is read from its runtime health', () => {
    const healthy = projectHealthIndicator({
      health: summary({ status: 'unknown', total_requests: 0 }),
      monitor: { status: 'not_applicable', runtime_status: 'healthy' },
    })
    expect(healthy).toMatchObject({ tone: 'healthy', label: 'Healthy' })
    // It has no address, and never will: reachability is not its next step.
    expect(healthy.detail).not.toContain('reachability')
    expect(
      projectHealthIndicator({
        monitor: {
          status: 'not_applicable',
          runtime_status: 'unhealthy',
          runtime_reason: 'The container is not running.',
        },
      })
    ).toMatchObject({ tone: 'down', detail: 'The container is not running.' })
    expect(
      projectHealthIndicator({
        monitor: { status: 'not_applicable', runtime_status: 'unknown' },
      })
    ).toMatchObject({ tone: 'idle', label: 'Health unknown' })
  })
  test('a background worker nothing observes is neutral and not sent to add a monitor', () => {
    const idle = projectHealthIndicator({
      health: summary({ status: 'unknown', total_requests: 0 }),
      monitor: { status: 'not_applicable', runtime_status: null },
    })
    expect(idle).toMatchObject({ tone: 'idle', label: 'Background worker' })
    expect(idle.detail).not.toContain('Add an uptime monitor')
    expect(idle.detail).not.toContain('nobody can reach')
  })
  test('a passing worker does not hide a failed public check', () => {
    expect(
      projectHealthIndicator({
        monitor: { status: 'down', runtime_status: 'healthy' },
      }).tone
    ).toBe('down')
  })
})

describe('up and reachable are two statuses', () => {
  const notReachable = {
    state: 'not_reachable',
    reachable: 0,
    total: 1,
    reason: 'shop.example.com has no DNS record.',
  }

  test('an app that answers and that visitors cannot get to is "Up · not reachable"', () => {
    const indicator = projectHealthIndicator({
      monitor: { status: 'operational', reachable: notReachable },
    })
    // The app's own status keeps its colour: a broken route is not "Down".
    expect(indicator).toMatchObject({ tone: 'healthy', label: 'Up' })
    expect(indicator.reach).toMatchObject({
      tone: 'bad',
      label: 'not reachable',
    })
    expect(indicator.reach?.detail).toContain(
      'shop.example.com has no DNS record.'
    )
    expect(healthLabel(indicator)).toBe('Up · not reachable')
  })

  test('the four readings', () => {
    const reachable = { state: 'reachable', reachable: 1, total: 1 }
    const label = (status: string, reach: typeof reachable | null) =>
      healthLabel(
        projectHealthIndicator({ monitor: { status, reachable: reach } })
      )
    expect(label('operational', reachable)).toBe('Up')
    expect(label('operational', notReachable)).toBe('Up · not reachable')
    expect(label('down', reachable)).toBe('Down')
    expect(label('down', notReachable)).toBe('Down · not reachable')
    // Not judged yet: nothing is claimed about the route.
    expect(label('operational', null)).toBe('Up')
    expect(label('down', null)).toBe('Down')
  })

  test('reachable in part, and only on this computer, are said too', () => {
    expect(
      healthLabel(
        projectHealthIndicator({
          monitor: {
            status: 'operational',
            reachable: { state: 'partly_reachable', reachable: 1, total: 2 },
          },
        })
      )
    ).toBe('Up · 1 of 2 reachable')
    const local = projectHealthIndicator({
      monitor: {
        status: 'operational',
        reachable: { state: 'local_only', reachable: 0, total: 1 },
      },
    })
    expect(healthLabel(local)).toBe('Up · this computer only')
    // Nothing failed: it is not coloured as trouble.
    expect(local.reach?.tone).toBe('idle')
  })

  test('the route is said beside traffic health too, when no monitor answers', () => {
    const indicator = projectHealthIndicator({
      health: summary(),
      monitor: { status: 'no_monitors', reachable: notReachable },
    })
    expect(healthLabel(indicator)).toBe('Healthy · not reachable')
  })

  test('nothing deployed and a background worker have nothing to reach', () => {
    for (const status of ['not_deployed', 'not_applicable'])
      expect(
        projectHealthIndicator({
          monitor: { status, reachable: notReachable },
        }).reach
      ).toBeUndefined()
  })
})
