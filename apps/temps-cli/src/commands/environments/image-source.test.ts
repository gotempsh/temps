// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { registerEnvironmentsCommands } from './index.js'
import { buildImageSourceRequest, describeLastDeployment, describeNextScan, describePause, withPaused } from './image-source.js'
import type { ImageSourceResponse } from '../../api/types.gen.js'
import { runWithApi } from '../../lib/mock-api.js'

const DIGEST = `sha256:${'ab12'.repeat(16)}`
const SOURCE = '/projects/4/environments/7/image-source'

function source(overrides: Partial<ImageSourceResponse> = {}): ImageSourceResponse {
  return {
    id: 1,
    project_id: 4,
    environment_id: 7,
    image: 'ghcr.io/org/app',
    registry_host: 'ghcr.io',
    repository: 'org/app',
    policy: 'tag',
    tag: 'latest',
    semver_range: null,
    tag_pattern: null,
    interval_seconds: 300,
    paused: false,
    next_scan_at: '2026-12-23T10:05:00Z',
    last_scan_at: null,
    last_scan_status: null,
    last_scan_error: null,
    consecutive_failures: 0,
    last_seen_tag: null,
    last_seen_digest: null,
    last_attempted_tag: null,
    last_attempted_digest: null,
    last_attempted_at: null,
    last_deployment: null,
    last_deployed: null,
    last_failed: null,
    pause_reason: null,
    paused_at: null,
    paused_by_deployment_id: null,
    configured_by: 1,
    created_at: '2026-12-23T10:00:00Z',
    updated_at: '2026-12-23T10:00:00Z',
    ...overrides,
  }
}

const ENVIRONMENTS = {
  'GET /projects/4/environments': [{ id: 7, slug: 'production', name: 'Production', deployment_config: {} }],
}

function status(found: ImageSourceResponse | null) {
  return { configured: found !== null, available: true, unavailable_reason: null, source: found }
}

const base = ['environments', 'image-source']

describe('buildImageSourceRequest', () => {
  test('--tag alone follows one tag', () => {
    expect(buildImageSourceRequest({ image: ' ghcr.io/org/app ', tag: 'stable' })).toEqual({
      image: 'ghcr.io/org/app',
      policy: 'tag',
      tag: 'stable',
      semver_range: null,
      tag_pattern: null,
      interval_seconds: undefined,
      paused: undefined,
    })
  })

  test('--semver-range alone picks the highest version in it', () => {
    expect(
      buildImageSourceRequest({ image: 'ghcr.io/org/app', semverRange: '>=1.0.0, <2.0.0', tagPattern: 'v(.*)', interval: '900', paused: true }),
    ).toEqual({
      image: 'ghcr.io/org/app',
      policy: 'semver',
      tag: null,
      semver_range: '>=1.0.0, <2.0.0',
      tag_pattern: 'v(.*)',
      interval_seconds: 900,
      paused: true,
    })
  })

  test('numerical and alphabetical are named with --policy', () => {
    expect(buildImageSourceRequest({ image: 'ghcr.io/org/app', policy: 'numerical', tagPattern: 'build-(\\d+)' })).toMatchObject({
      policy: 'numerical',
      tag: null,
      semver_range: null,
      tag_pattern: 'build-(\\d+)',
    })
    expect(buildImageSourceRequest({ image: 'ghcr.io/org/app', policy: 'alphabetical' })).toMatchObject({
      policy: 'alphabetical',
      tag_pattern: null,
    })
  })

  test('a registry port is not mistaken for a tag', () => {
    expect(buildImageSourceRequest({ image: 'registry.example:5000/team/app', tag: 'v1' }).image).toBe(
      'registry.example:5000/team/app',
    )
  })

  test.each([
    [{ image: 'ghcr.io/org/app:v1', tag: 'v1' }, 'without a tag or digest'],
    [{ image: `ghcr.io/org/app@${DIGEST}`, tag: 'v1' }, 'without a tag or digest'],
    [{ image: '  ', tag: 'v1' }, '--image is required'],
    [{ image: 'ghcr.io/org/app' }, 'Say which tag to deploy'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', semverRange: '*' }, 'Say which tag to deploy'],
    [{ image: 'ghcr.io/org/app', policy: 'newest' }, 'Unknown --policy "newest"'],
    [{ image: 'ghcr.io/org/app', policy: 'tag' }, '--policy tag needs --tag'],
    [{ image: 'ghcr.io/org/app', policy: 'tag', tag: 'v1', tagPattern: 'v.*' }, '--tag-pattern does not apply to --policy tag'],
    [{ image: 'ghcr.io/org/app', policy: 'semver' }, '--policy semver needs --semver-range'],
    [{ image: 'ghcr.io/org/app', policy: 'semver', tag: 'v1', semverRange: '*' }, '--tag does not apply to --policy semver'],
    [{ image: 'ghcr.io/org/app', policy: 'numerical', semverRange: '*' }, '--semver-range does not apply to --policy numerical'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', interval: '30' }, '--interval must be a whole number from 60 to 86400'],
    [{ image: 'ghcr.io/org/app', tag: 'v1', interval: '5m' }, '--interval'],
  ])('%p is refused: %s', (options, message) => {
    expect(() => buildImageSourceRequest(options)).toThrow(message)
  })
})

test('withPaused changes nothing but the pause', () => {
  const saved = source({ policy: 'semver', tag: null, semver_range: '>=1.0.0', tag_pattern: 'v(.*)', interval_seconds: 900 })
  expect(withPaused(saved, true)).toEqual({
    image: 'ghcr.io/org/app',
    policy: 'semver',
    tag: null,
    semver_range: '>=1.0.0',
    tag_pattern: 'v(.*)',
    interval_seconds: 900,
    paused: true,
  })
})

test('the next scan is described as a time ahead, never as "ago"', () => {
  const now = Date.parse('2026-12-23T10:00:00Z')
  expect(describeNextScan('2026-12-23T09:59:00Z', now)).toBe('due now')
  expect(describeNextScan('2026-12-23T10:00:00Z', now)).toBe('due now')
  expect(describeNextScan('2026-12-23T10:00:42Z', now)).toBe('in 42s')
  expect(describeNextScan('2026-12-23T10:05:00Z', now)).toBe('in 5m')
  expect(describeNextScan('2026-12-23T16:00:00Z', now)).toBe('in 6h')
})

test('a pause says when a rollback caused it, and how to end it', () => {
  expect(describePause(source({ paused: true, pause_reason: 'manual' }))).toBe('paused')
  const rollback = describePause(source({ paused: true, pause_reason: 'rollback', paused_by_deployment_id: 41 }))
  expect(rollback).toContain('after a rollback (deployment 41)')
  expect(rollback).toContain('resume')
})

test('the last deployment names its number and state', () => {
  expect(describeLastDeployment(source())).toBe('nothing yet')
  const last_deployment = { deployment_id: 7, state: 'failed', tag: 'v2', digest: DIGEST }
  expect(describeLastDeployment(source({ last_attempted_tag: 'v2', last_attempted_digest: DIGEST, last_deployment }))).toBe(
    `v2 ${DIGEST}, deployment 7 failed`,
  )
})

describe('temps environments image-source', () => {
  test('invalid flags fail before any request', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app:v1', '--tag', 'v1'], {})
    expect(run.error?.message ?? run.stderr).toContain('without a tag or digest')
    expect(run.requests).toEqual([])
  })

  test('set sends the configuration and reports what is followed', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest', '--interval', '120'],
      { ...ENVIRONMENTS, [`PUT ${SOURCE}`]: source({ interval_seconds: 120 }) },
    )
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `PUT ${SOURCE}`,
        body: { image: 'ghcr.io/org/app', policy: 'tag', tag: 'latest', semver_range: null, tag_pattern: null, interval_seconds: 120 },
      },
    ])
    expect(run.stdout).toContain('follows ghcr.io/org/app')
    expect(run.stdout).toContain('tag latest')
  })

  test('a refused save names the reason and exits non-zero', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'set', 'production', '-p', '4', '--image', 'ghcr.io/org/app', '--tag', 'latest'],
      {
        ...ENVIRONMENTS,
        [`PUT ${SOURCE}`]: Response.json(
          { title: 'Insufficient Permissions', status: 403, detail: 'This operation requires the deployments:create permission' },
          { status: 403 },
        ),
      },
    )
    expect(run.error?.message).toContain('Could not save the image source')
    expect(run.error?.message).toContain('deployments:create')
  })

  test('show prints the last scan and what was deployed', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(
        source({
          last_scan_status: 'failed',
          last_scan_error: 'The registry refused the credentials',
          consecutive_failures: 3,
          last_attempted_tag: 'latest',
          last_attempted_digest: DIGEST,
        }),
      ),
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('ghcr.io/org/app')
    expect(run.stdout).toContain('failed: The registry refused the credentials')
    expect(run.stdout).toContain('3 in a row')
    expect(run.stdout).toContain(DIGEST)
  })

  test('show says why Temps paused a source and which image it holds back', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(
        source({
          paused: true,
          pause_reason: 'rollback',
          paused_by_deployment_id: 41,
          last_scan_status: 'held',
          last_seen_tag: 'v2',
          last_scan_error: 'Deployment 40 of this image failed',
          last_failed: { deployment_id: 40, state: 'failed', tag: 'v2', digest: DIGEST },
        }),
      ),
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('after a rollback (deployment 41)')
    expect(run.stdout).toContain('not deployed: Deployment 40 of this image failed')
    expect(run.stdout).toContain('deployment 40')
  })

  test('show --json prints the status as the server sent it', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4', '--json'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(null),
    })
    expect(JSON.parse(run.stdout)).toEqual(status(null))
  })

  test('show on an environment that follows nothing says how to follow one', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'show', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      'GET /projects/4': { id: 4, slug: 'web', name: 'Web' },
      [`GET ${SOURCE}`]: status(null),
    })
    expect(run.error).toBeUndefined()
    expect(run.stdout).toContain('follows no image')
    expect(run.stdout).toContain('image-source set production')
  })

  test('sync --redeploy asks for a redeploy', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'sync', 'production', '-p', '4', '--redeploy'], {
      ...ENVIRONMENTS,
      [`POST ${SOURCE}/sync`]: source(),
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([{ request: `POST ${SOURCE}/sync`, body: { redeploy: true } }])
    expect(run.stdout).toContain('deploys what the registry serves unless the environment already runs it')
  })

  test('pause saves the same configuration, paused', async () => {
    const saved = source({ policy: 'semver', tag: null, semver_range: '>=1.0.0', interval_seconds: 900 })
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'pause', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(saved),
      [`PUT ${SOURCE}`]: { ...saved, paused: true },
    })
    expect(run.error).toBeUndefined()
    expect(run.bodies).toEqual([
      {
        request: `PUT ${SOURCE}`,
        body: { image: 'ghcr.io/org/app', policy: 'semver', tag: null, semver_range: '>=1.0.0', tag_pattern: null, interval_seconds: 900, paused: true },
      },
    ])
    expect(run.stdout).toContain('no longer scans ghcr.io/org/app')
  })

  test('pause on an environment that follows nothing changes nothing', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'pause', 'production', '-p', '4'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(null),
    })
    expect(run.error?.message).toContain('follows no image')
    expect(run.requests.some(request => request.startsWith('PUT '))).toBe(false)
  })

  test('remove --yes deletes the source and names the image', async () => {
    const run = await runWithApi(registerEnvironmentsCommands, [...base, 'remove', 'production', '-p', '4', '--yes'], {
      ...ENVIRONMENTS,
      [`GET ${SOURCE}`]: status(source()),
      [`DELETE ${SOURCE}`]: new Response(null, { status: 204 }),
    })
    expect(run.error).toBeUndefined()
    expect(run.requests).toContain(`DELETE ${SOURCE}`)
    expect(run.stdout).toContain('no longer follows ghcr.io/org/app')
  })

  test('remove without --yes and without a terminal deletes nothing', async () => {
    const run = await runWithApi(
      registerEnvironmentsCommands,
      [...base, 'remove', 'production', '-p', '4'],
      { ...ENVIRONMENTS, [`GET ${SOURCE}`]: status(source()) },
      { stdin: '' },
    )
    expect(run.requests).not.toContain(`DELETE ${SOURCE}`)
  })
})
