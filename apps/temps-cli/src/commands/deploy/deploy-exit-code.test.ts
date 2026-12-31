// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Every deploy variant exits non-zero when the deploy did not happen or the
 * deployment did not go live, and 0 only when it did. A CI pipeline step that
 * runs `temps deploy` relies on this: an exit 0 after a failure lets the
 * pipeline carry on as if the release had shipped.
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { registerDeployCommands } from './index.js'
import { registerUpCommand } from '../up/index.js'
import { runWithApi, type MockRoute } from '../../lib/mock-api.js'

const GIT_PROJECT = {
  id: 7,
  slug: 'web',
  name: 'web',
  source_type: 'git',
  git_provider_connection_id: 3,
  repo_owner: 'acme',
  repo_name: 'shop',
  main_branch: 'main',
}
const ENVIRONMENTS = [{ id: 2, name: 'production', is_preview: false }]

/**
 * The API a git deploy talks to: the project, its environments, the list the
 * CLI polls to find the deployment its trigger created (41 before the
 * trigger, 42 after), and deployment 42 itself in `status`.
 */
function gitDeployRoutes(status: string, extra: Record<string, MockRoute> = {}): Record<string, MockRoute> {
  let listed = 0
  return {
    'GET /projects/by-slug/web': GIT_PROJECT,
    'GET /projects/7/environments': ENVIRONMENTS,
    'GET /projects/7/deployments': () => ({ deployments: listed++ === 0 ? [{ id: 41 }] : [{ id: 42 }, { id: 41 }] }),
    'POST /projects/7/trigger-pipeline': { message: 'Pipeline triggered' },
    'GET /projects/7/deployments/42': {
      id: 42,
      status,
      cancelled_reason: status === 'failed' ? 'Build step exited with code 2' : undefined,
    },
    'GET /projects/7/deployments/42/jobs': { jobs: [] },
    ...extra,
  }
}

const problem = (status: number, detail: string) =>
  Response.json({ title: 'Error', detail }, { status, headers: { 'content-type': 'application/problem+json' } })

describe('temps deploy (git) exit status', () => {
  test('a project the API cannot find exits 1', async () => {
    const run = await runWithApi(registerDeployCommands, ['deploy', '-p', 'web', '--yes'], {
      'GET /projects/by-slug/web': problem(404, 'Project web not found'),
    })
    expect(run.exitCode).toBe(1)
    expect(run.requests).not.toContain('POST /projects/7/trigger-pipeline')
  })

  test('a trigger the API rejects exits 1', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes', '--no-wait'],
      gitDeployRoutes('running', { 'POST /projects/7/trigger-pipeline': problem(422, 'Branch main does not exist') }),
    )
    expect(run.requests).toContain('POST /projects/7/trigger-pipeline')
    expect(run.exitCode).toBe(1)
  })

  test('a deployment that finishes failed exits 1', async () => {
    const run = await runWithApi(registerDeployCommands, ['deploy', '-p', 'web', '--yes'], gitDeployRoutes('failed'))
    expect(run.requests).toContain('GET /projects/7/deployments/42')
    expect(run.exitCode).toBe(1)
  })

  test('a deployment superseded mid-flight (stopped) exits 1 at once instead of waiting out the timeout', async () => {
    const run = await runWithApi(registerDeployCommands, ['deploy', '-p', 'web', '--yes'], gitDeployRoutes('stopped'))
    expect(run.exitCode).toBe(1)
  }, 15_000)

  test('a started deployment whose list cannot be read exits 3: its outcome is unknown', async () => {
    const unreadable = () => problem(500, 'database unavailable')
    const before = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes'],
      gitDeployRoutes('running', { 'GET /projects/7/deployments': unreadable }),
    )
    expect(before.requests).toContain('POST /projects/7/trigger-pipeline')
    expect(before.stdout + before.stderr).toContain('its outcome is unknown')
    expect(before.exitCode).toBe(3)

    let listed = 0
    const after = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes'],
      gitDeployRoutes('running', {
        'GET /projects/7/deployments': () => (listed++ === 0 ? { deployments: [{ id: 41 }] } : problem(403, 'not allowed')),
      }),
    )
    expect(after.stdout + after.stderr).toContain('its status could not be read')
    expect(after.exitCode).toBe(3)
    // A refusal is final: it is not asked for again.
    expect(listed).toBe(2)

    const unread = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes'],
      gitDeployRoutes('running', { 'GET /projects/7/deployments/42': () => problem(403, 'not allowed') }),
    )
    expect(unread.requests).toContain('GET /projects/7/deployments/42')
    expect(unread.exitCode).toBe(3)
  }, 90_000)

  test('temps up exits like temps deploy: 3 when unknown, 1 when failed', async () => {
    const up = (extra: Record<string, MockRoute> = {}, status = 'failed') =>
      runWithApi(registerUpCommand, ['up', '-p', 'web', '--yes', '--branch', 'main'], gitDeployRoutes(status, extra))
    const refused = () => problem(403, 'not allowed')

    const unlisted = await up({ 'GET /projects/7/deployments': refused })
    expect(unlisted.requests).toContain('POST /projects/7/trigger-pipeline')
    expect(unlisted.stdout + unlisted.stderr).toContain('its outcome is unknown')
    expect(unlisted.exitCode).toBe(3)
    let listed = 0
    const lost = await up({
      'GET /projects/7/deployments': () => (listed++ === 0 ? { deployments: [{ id: 41 }] } : refused()),
    })
    expect(lost.stdout + lost.stderr).toContain('its status could not be read')
    expect(lost.exitCode).toBe(3)
    expect(listed).toBe(2)
    const unread = await up({ 'GET /projects/7/deployments/42': refused })
    expect(unread.requests).toContain('GET /projects/7/deployments/42')
    expect(unread.exitCode).toBe(3)
    expect((await up()).exitCode).toBe(1)
  }, 90_000)

  test('an --environment the project does not have exits 1 without deploying anywhere', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes', '--environment', 'staging'],
      gitDeployRoutes('completed'),
    )
    expect(run.exitCode).toBe(1)
    expect(run.stderr).toContain('Environment "staging" not found in project "web". Available: production')
    expect(run.requests).not.toContain('POST /projects/7/trigger-pipeline')
  })

  test('a deployment that completes exits 0', async () => {
    const run = await runWithApi(registerDeployCommands, ['deploy', '-p', 'web', '--yes'], gitDeployRoutes('completed'))
    expect(run.requests).toContain('GET /projects/7/deployments/42')
    expect(run.error).toBeUndefined()
    expect(run.exitCode).toBe(0)
  })

  test('--no-wait exits 0 once the deployment is triggered', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy', '-p', 'web', '--yes', '--no-wait'],
      gitDeployRoutes('running'),
    )
    expect(run.requests).toContain('POST /projects/7/trigger-pipeline')
    expect(run.exitCode).toBe(0)
  })
})

describe('temps deploy:image exit status', () => {
  const routes = (status: string, extra: Record<string, MockRoute> = {}): Record<string, MockRoute> => ({
    'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' },
    'GET /projects/7/environments': ENVIRONMENTS,
    'POST /projects/7/environments/2/deploy/image': { id: 42, slug: 'd-42' },
    'GET /projects/7/deployments/42': { id: 42, status },
    'GET /projects/7/deployments/42/jobs': { jobs: [] },
    ...extra,
  })

  test('a project the API cannot find exits 1', async () => {
    const run = await runWithApi(registerDeployCommands, ['deploy:image', '--image', 'shop:1', '-p', 'web', '--yes'], {
      'GET /projects/by-slug/web': problem(404, 'Project web not found'),
    })
    expect(run.exitCode).toBe(1)
  })

  test('a deploy request the API rejects exits 1', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:image', '--image', 'shop:1', '-p', 'web', '--yes'],
      routes('running', {
        'POST /projects/7/environments/2/deploy/image': problem(400, 'Image shop:1 cannot be pulled'),
      }),
    )
    expect(run.exitCode).toBe(1)
  })

  test('an --environment the project does not have exits 1', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:image', '--image', 'shop:1', '-p', 'web', '--yes', '--environment', 'staging'],
      routes('completed'),
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests.some((r) => r.startsWith('POST'))).toBe(false)
  })

  test('a deployment that finishes failed exits 1, and one that completes exits 0', async () => {
    const failed = await runWithApi(
      registerDeployCommands,
      ['deploy:image', '--image', 'shop:1', '-p', 'web', '--yes'],
      routes('failed'),
    )
    expect(failed.exitCode).toBe(1)
    const completed = await runWithApi(
      registerDeployCommands,
      ['deploy:image', '--image', 'shop:1', '-p', 'web', '--yes'],
      routes('completed'),
    )
    expect(completed.exitCode).toBe(0)
  })
})

describe('temps deploy:static exit status', () => {
  let site: string
  beforeAll(async () => {
    site = await mkdtemp(join(tmpdir(), 'temps-exit-static-'))
    await writeFile(join(site, 'index.html'), '<h1>hi</h1>')
  })
  afterAll(async () => {
    await rm(site, { recursive: true, force: true })
  })

  const routes = (status: string, extra: Record<string, MockRoute> = {}): Record<string, MockRoute> => ({
    'GET /projects/by-slug/web': { id: 7, slug: 'web', name: 'web' },
    'GET /projects/7/environments': ENVIRONMENTS,
    'POST /projects/7/upload/static': { id: 5 },
    'POST /projects/7/environments/2/deploy/static': { id: 42, slug: 'd-42' },
    'GET /projects/7/deployments/42': { id: 42, status },
    'GET /projects/7/deployments/42/jobs': { jobs: [] },
    ...extra,
  })

  test('a path that does not exist exits 1 before any request', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:static', '--path', join(site, 'missing'), '-p', 'web', '--yes'],
      {},
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests).toEqual([])
  })

  test('an upload the API rejects exits 1', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:static', '--path', site, '-p', 'web', '--yes'],
      routes('running', { 'POST /projects/7/upload/static': problem(413, 'Bundle too large') }),
    )
    expect(run.exitCode).toBe(1)
  })

  test('a deployment that finishes failed exits 1, and one that completes exits 0', async () => {
    const failed = await runWithApi(
      registerDeployCommands,
      ['deploy:static', '--path', site, '-p', 'web', '--yes'],
      routes('failed'),
    )
    expect(failed.requests).toContain('GET /projects/7/deployments/42')
    expect(failed.exitCode).toBe(1)
    const completed = await runWithApi(
      registerDeployCommands,
      ['deploy:static', '--path', site, '-p', 'web', '--yes'],
      routes('completed'),
    )
    expect(completed.exitCode).toBe(0)
  })
})

describe('temps deploy:local-image exit status', () => {
  test('a project the API cannot find exits 1 before anything is built', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:local-image', '--image', 'shop:local', '--no-build', '-p', 'web', '--yes'],
      { 'GET /projects/by-slug/web': problem(404, 'Project web not found') },
    )
    expect(run.exitCode).toBe(1)
  })

  test('an invalid --timeout exits 1', async () => {
    const run = await runWithApi(
      registerDeployCommands,
      ['deploy:local-image', '--image', 'shop:local', '--no-build', '-p', 'web', '--yes', '--timeout', 'soon'],
      {},
    )
    expect(run.exitCode).toBe(1)
    expect(run.requests).toEqual([])
  })
})
