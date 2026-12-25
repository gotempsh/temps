// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import type { DeploymentJobResponse, DeploymentResponse } from '@/api/client'
import {
  awaitsFirstDeployment,
  deploymentSteps,
  firstDeployment,
} from './deployment-progress'

const job = (
  id: number,
  job_type: string,
  status: string,
  execution_order = id
) =>
  ({
    id,
    job_id: `job-${id}`,
    job_type,
    status,
    execution_order,
  }) as DeploymentJobResponse

describe('deploymentSteps', () => {
  test('says what a deployment is doing, and leaves out what it does not wait for', () => {
    const steps = deploymentSteps([
      job(3, 'DeployImageJob', 'pending'),
      job(1, 'DownloadRepoJob', 'success'),
      job(5, 'TakeScreenshotJob', 'pending'),
      job(2, 'BuildImageJob', 'running'),
      job(4, 'MarkDeploymentCompleteJob', 'pending'),
    ])
    expect(steps.map((s) => [s.label, s.state])).toEqual([
      ['Get your code', 'done'],
      ['Build your app', 'active'],
      ['Start your app', 'waiting'],
      ['Connect its address', 'waiting'],
    ])
  })

  test('between two jobs the next one is what is going on', () => {
    const steps = deploymentSteps([
      job(1, 'PullExternalImageJob', 'success'),
      job(2, 'DeployImageJob', 'waiting'),
      job(3, 'MarkDeploymentCompleteJob', 'pending'),
    ])
    expect(steps.map((s) => s.state)).toEqual(['done', 'active', 'waiting'])
  })

  test('after a failure nothing is said to be running', () => {
    const steps = deploymentSteps([
      job(1, 'BuildImageJob', 'failure'),
      job(2, 'DeployImageJob', 'pending'),
    ])
    expect(steps.map((s) => s.state)).toEqual(['failed', 'waiting'])
  })

  test('a step cancelled because an earlier one failed did not fail itself', () => {
    const steps = deploymentSteps([
      job(1, 'PullExternalImageJob', 'success'),
      job(2, 'DeployImageJob', 'failure'),
      job(3, 'MarkDeploymentCompleteJob', 'cancelled'),
    ])
    expect(steps.map((s) => s.state)).toEqual(['done', 'failed', 'waiting'])
  })
})

describe('firstDeployment', () => {
  const NOW = Date.parse('2026-01-02T12:00:00Z')
  const deployment = (id: number, status: string, finished_at?: string) =>
    ({
      id,
      status,
      created_at: '2026-01-02T11:00:00Z',
      finished_at,
    }) as DeploymentResponse
  const page = (...deployments: DeploymentResponse[]) => ({
    deployments,
    total: deployments.length,
  })

  test('is the newest one while nothing has been live before', () => {
    expect(firstDeployment(page(deployment(1, 'running')), NOW)?.id).toBe(1)
    expect(
      firstDeployment(
        page(deployment(1, 'failed'), deployment(2, 'running')),
        NOW
      )?.id
    ).toBe(2)
  })

  test('a project that was live before is not new', () => {
    expect(
      firstDeployment(
        page(deployment(2, 'running'), deployment(1, 'completed')),
        NOW
      )
    ).toBeUndefined()
    expect(
      firstDeployment(
        { deployments: [deployment(9, 'failed')], total: 40 },
        NOW
      )
    ).toBeUndefined()
    expect(firstDeployment({ deployments: [], total: 0 }, NOW)).toBeUndefined()
    expect(firstDeployment(undefined, NOW)).toBeUndefined()
  })

  test('a live app is introduced for a day, not forever', () => {
    expect(
      firstDeployment(
        page(deployment(1, 'completed', '2026-01-02T11:01:00Z')),
        NOW
      )?.id
    ).toBe(1)
    expect(
      firstDeployment(
        page(deployment(1, 'completed', '2026-01-01T11:01:00Z')),
        NOW
      )
    ).toBeUndefined()
  })

  test('is followed after it settled, until it is no longer introduced', () => {
    const at = '2026-01-02T11:01:00Z'
    const follows = (...deployments: DeploymentResponse[]) =>
      awaitsFirstDeployment(page(...deployments), NOW)
    // Live, then paused by another client, then resumed.
    for (const status of ['running', 'completed', 'paused', 'deployed'])
      expect(follows(deployment(1, status, at))).toBe(true)
    expect(follows()).toBe(true)
    // Introduced for long enough, or not new at all.
    expect(follows(deployment(1, 'completed', '2026-01-01T11:01:00Z'))).toBe(
      false
    )
    expect(
      follows(deployment(2, 'paused', at), deployment(1, 'completed', at))
    ).toBe(false)
  })

  test('a paused app is not being deployed, and a resumed one is live', () => {
    const at = '2026-01-02T11:01:00Z'
    expect(firstDeployment(page(deployment(1, 'paused', at)), NOW)).toBe(
      undefined
    )
    expect(firstDeployment(page(deployment(1, 'deployed', at)), NOW)?.id).toBe(
      1
    )
    expect(
      firstDeployment(
        page(deployment(1, 'deployed', '2026-01-01T11:01:00Z')),
        NOW
      )
    ).toBeUndefined()
  })

  test('the one a second deployment replaced was live, though it is stopped now', () => {
    const at = '2026-01-02T11:01:00Z'
    const second = deployment(2, 'completed', '2026-01-02T11:30:00Z')
    expect(
      firstDeployment(page(second, deployment(1, 'stopped', at)), NOW)
    ).toBeUndefined()
    // Stopped before it finished, or overtaken on the way: never live.
    expect(
      firstDeployment(page(second, deployment(1, 'stopped')), NOW)?.id
    ).toBe(2)
    const overtaken = {
      ...deployment(1, 'stopped', at),
      cancelled_reason: 'Superseded by a newer deployment',
    }
    expect(firstDeployment(page(second, overtaken), NOW)?.id).toBe(2)
  })
})
