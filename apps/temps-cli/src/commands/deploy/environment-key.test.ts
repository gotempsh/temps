// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Deploying with an API key limited to one environment. The server refuses
 * such a key the project and the project's list of environments (HTTP 403),
 * and accepts the deploy request, which names both by ID.
 */

import { afterAll, beforeAll, describe, expect, test } from 'bun:test'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { registerDeployCommands } from './index.js'
import { runWithApi, type MockRoute, type MockRun } from '../../lib/mock-api.js'

const problem = (status: number, title: string, detail: string) => () =>
  Response.json({ title, detail }, { status, headers: { 'content-type': 'application/problem+json' } })
const outOfScope = problem(403, 'API Key Scope Denied', 'This API key is confined to project 7 environment 9')

/** The API as a key confined to environment 9 of project 7 sees it. */
const confined = (extra: Record<string, MockRoute> = {}): Record<string, MockRoute> => ({
  'GET /projects/by-slug/web': outOfScope,
  'GET /projects/7': outOfScope,
  'GET /projects/7/environments': outOfScope,
  'POST /projects/7/upload/static': { id: 5 },
  'POST /projects/7/environments/9/deploy/image': { id: 42, slug: 'd-42' },
  'POST /projects/7/environments/9/deploy/static': { id: 42, slug: 'd-42' },
  'GET /projects/7/deployments/42': { id: 42, status: 'completed' },
  'GET /projects/7/deployments/42/jobs': { jobs: [] },
  ...extra,
})

let site: string
beforeAll(async () => {
  site = await mkdtemp(join(tmpdir(), 'temps-environment-key-'))
  await writeFile(join(site, 'index.html'), '<h1>hi</h1>')
})
afterAll(async () => {
  await rm(site, { recursive: true, force: true })
})

const image = ['deploy:image', '--image', 'shop:1', '--yes']
const run = (args: string[], routes = confined()): Promise<MockRun> => runWithApi(registerDeployCommands, args, routes)
const deploys = (result: MockRun) => result.requests.filter((request) => request.includes('/deploy/'))

describe('an environment key naming its target by ID', () => {
  for (const flags of [
    ['--environment-id', '9'],
    ['--environment', '9'],
  ]) {
    test(`deploy:image --project 7 ${flags.join(' ')} deploys and follows the deployment`, async () => {
      const result = await run([...image, '-p', '7', ...flags])
      expect(result.error).toBeUndefined()
      expect(deploys(result)).toEqual(['POST /projects/7/environments/9/deploy/image'])
      expect(result.requests).toContain('GET /projects/7/deployments/42')
      expect(result.exitCode).toBe(0)
    })
  }

  test('deploy:static uploads and deploys to the environment', async () => {
    const result = await run(['deploy:static', '--path', site, '--yes', '-p', '7', '--environment-id', '9'])
    expect(result.requests).toContain('POST /projects/7/upload/static')
    expect(deploys(result)).toEqual(['POST /projects/7/environments/9/deploy/static'])
    expect(result.exitCode).toBe(0)
  })

  test('deploy:local-image gets past the lookups', async () => {
    // Without a Dockerfile it stops right after them, before it asks Docker.
    const result = await run([
      'deploy:local-image', '--dockerfile', join(site, 'missing'), '--yes', '-p', '7', '--environment-id', '9',
    ])
    const printed = result.stdout + result.stderr
    expect(printed).toContain('Environment #9')
    expect(printed).toContain('Dockerfile not found')
    expect(printed).not.toContain('Could not look up')
  })
})

describe('a name an environment key may not look up', () => {
  for (const [command, args] of Object.entries({
    'deploy:image': image,
    'deploy:static': ['deploy:static', '--path', '.', '--yes'],
    'deploy:local-image': ['deploy:local-image', '--image', 'shop:local', '--no-build', '--yes'],
  })) {
    test(`${command}: a project slug is refused by the key's scope, not "not found"`, async () => {
      const result = await run([...args, '-p', 'web', '--environment-id', '9'])
      const printed = result.stdout + result.stderr
      expect(printed).toContain('Could not look up project "web" by name')
      expect(printed).toContain("the API key's scope does not allow it")
      expect(printed).toContain('confined to project 7 environment 9')
      expect(printed).toContain('--environment-id')
      expect(printed).not.toContain('not found')
      expect(deploys(result)).toEqual([])
      expect(result.exitCode).toBe(1)
    })

    test(`${command}: so is an environment name, the default one included`, async () => {
      const result = await run([...args, '-p', '7'])
      const printed = result.stdout + result.stderr
      expect(printed).toContain('Could not look up environment "production" by name')
      expect(printed).toContain("the API key's scope does not allow it")
      expect(printed).toContain('--environment-id')
      expect(printed).not.toContain('No environments found')
      expect(deploys(result)).toEqual([])
      expect(result.exitCode).toBe(1)
    })
  }

  test('temps deploy (git) says what the key cannot do', async () => {
    const result = await run(['deploy', '-p', 'web', '--yes'])
    const printed = result.stdout + result.stderr
    expect(printed).toContain("the API key's scope does not allow it")
    expect(printed).toContain('deploy:image')
    expect(printed).not.toContain('not found')
    expect(result.exitCode).toBe(1)
  })
})

describe('lookups that are not refused behave as before', () => {
  const visible = {
    'GET /projects/7': { id: 7, slug: 'web', name: 'web' },
    'GET /projects/7/environments': [{ id: 9, name: 'staging' }],
  }

  test('a missing project ID is still not found', async () => {
    const result = await run([...image, '-p', '7'], { 'GET /projects/7': problem(404, 'Project Not Found', 'no project 7') })
    expect(result.stdout + result.stderr).toContain('Project with ID "7" not found')
    expect(deploys(result)).toEqual([])
    expect(result.exitCode).toBe(1)
  })

  test('another error is reported as what it is', async () => {
    const result = await run([...image, '-p', 'web'], {
      'GET /projects/by-slug/web': problem(401, 'Unauthorized', 'The API key has expired'),
    })
    const printed = result.stdout + result.stderr
    expect(printed).toContain('The API key has expired')
    expect(printed).not.toContain('not found')
  })

  test('a readable list still decides what --environment names', async () => {
    const byId = await run([...image, '-p', '7', '--environment', '9'], confined(visible))
    expect(deploys(byId)).toEqual(['POST /projects/7/environments/9/deploy/image'])
    const unknown = await run([...image, '-p', '7', '--environment', '10'], confined(visible))
    expect(unknown.stderr).toContain('Environment "10" not found in project "7". Available: staging')
    expect(deploys(unknown)).toEqual([])
  })

  test('an --environment-id that is not a whole number starts nothing', async () => {
    const result = await run([...image, '-p', '7', '--environment-id', '9abc'])
    expect(result.error?.message).toContain('--environment-id must be a whole number')
    expect(deploys(result)).toEqual([])
  })
})

describe('a deployment that was started and cannot be followed', () => {
  test('exits 3: neither 0 nor the 1 of a deployment that failed', async () => {
    // What a server without this route for environment keys answers.
    const refused = await run([...image, '-p', '7', '--environment-id', '9'], confined({ 'GET /projects/7/deployments/42': outOfScope }))
    expect(deploys(refused)).toHaveLength(1)
    expect(refused.exitCode).toBe(3)

    const failed = await run([...image, '-p', '7', '--environment-id', '9'], confined({ 'GET /projects/7/deployments/42': { id: 42, status: 'failed' } }))
    expect(failed.exitCode).toBe(1)
  })

  test('deploy:static exits 3 too, and --no-wait does not ask', async () => {
    const args = ['deploy:static', '--path', site, '--yes', '-p', '7', '--environment-id', '9']
    const routes = confined({ 'GET /projects/7/deployments/42': outOfScope })
    expect((await run(args, routes)).exitCode).toBe(3)
    const background = await run([...args, '--no-wait'], routes)
    expect(background.requests).not.toContain('GET /projects/7/deployments/42')
    expect(background.exitCode).toBe(0)
  })
})
