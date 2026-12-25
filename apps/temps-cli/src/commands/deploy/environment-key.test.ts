// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Deploying with an API key limited to one environment. The server refuses
 * such a key the project and the project's list of environments (HTTP 403),
 * and accepts the deploy request, which names both by ID.
 */

import { afterAll, beforeAll, describe, expect, spyOn, test } from 'bun:test'
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { delimiter, join } from 'node:path'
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
/** What the watched deployment draws, which goes around `console`. */
async function drawn(args: string[], routes = confined()): Promise<string> {
  let text = ''
  const write = spyOn(process.stdout, 'write').mockImplementation(((chunk: unknown) => {
    text += String(chunk)
    return true
  }) as typeof process.stdout.write)
  try {
    await run(args, routes)
  } finally {
    write.mockRestore()
  }
  return text
}
const deploys = (result: MockRun) => result.requests.filter((request) => request.includes('/deploy/'))

describe('an environment key naming its target by ID', () => {
  for (const flags of [
    ['--environment-id', '9'],
    ['--environment', '9'],
  ]) {
    test(`deploy:image --project 7 ${flags.join(' ')} deploys and follows the deployment`, async () => {
      const result = await run([...image, '-p', '7', ...flags])
      expect(result.error).toBeUndefined()
      expect(result.stdout + result.stderr).toContain("Using project ID 7: this API key may not read the project's details")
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
      expect(printed).toContain("the project's with --project and the environment's with --environment-id")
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
    expect(printed).toContain('Use a key for the whole project')
    expect(printed).toContain('With such a key, deploy an image or files instead: deploy:image')
    expect(printed).not.toContain('not found')
    expect(result.exitCode).toBe(1)
  })
})

describe('lookups that are not refused behave as before', () => {
  const visible = {
    'GET /projects/7': { id: 7, slug: 'web', name: 'web' },
    'GET /projects/7/environments': [{ id: 9, name: 'staging' }],
  }

  test('a missing project slug is still not found', async () => {
    const result = await run([...image, '-p', 'web'], { 'GET /projects/by-slug/web': problem(404, 'Project Not Found', 'no web') })
    expect(result.stdout + result.stderr).toContain('Project "web" not found')
    expect(result.exitCode).toBe(1)
  })

  test('only a whole positive number is looked up as an ID', async () => {
    for (const slug of ['0', '0x7', '7e0']) {
      expect((await run([...image, '-p', slug])).requests).toEqual([`GET /projects/by-slug/${slug}`])
    }
  })

  test('says which project and environment were found, and where the project was named', async () => {
    const before = process.env.TEMPS_PROJECT
    const directory = process.cwd()
    // A project linked to the checkout would win over the variable.
    process.chdir(site)
    process.env.TEMPS_PROJECT = '7'
    try {
      for (const project of [visible['GET /projects/7'], { data: visible['GET /projects/7'] }]) {
        const result = await run([...image, '--environment-id', '9'], confined({ ...visible, 'GET /projects/7': project }))
        const printed = result.stdout + result.stderr
        expect(printed).toMatch(/Using project .*7.* \(from env-var\)/)
        expect(printed).toContain('Found project: web')
        expect(printed).toContain('staging')
        expect(deploys(result)).toEqual(['POST /projects/7/environments/9/deploy/image'])
      }
    } finally {
      process.chdir(directory)
      if (before === undefined) delete process.env.TEMPS_PROJECT
      else process.env.TEMPS_PROJECT = before
    }
  })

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
    expect(unknown.stderr).toContain('Environment "10" not found in project "web". Available: staging')
    expect(deploys(unknown)).toEqual([])
  })

  test('an empty --environment means production, or else the first one', async () => {
    const listed = (names: string[]) =>
      confined({
        ...visible,
        'GET /projects/7/environments': names.map((name, index) => ({ id: 8 + index, name })),
        'POST /projects/7/environments/8/deploy/image': { id: 42, slug: 'd-42' },
      })
    const production = await run([...image, '-p', '7', '--environment', ''], listed(['staging', 'production']))
    expect(deploys(production)).toEqual(['POST /projects/7/environments/9/deploy/image'])
    const first = await run([...image, '-p', '7', '--environment', ''], listed(['staging', 'preview']))
    expect(deploys(first)).toEqual(['POST /projects/7/environments/8/deploy/image'])
  })

  for (const [name, answer, reason] of [
    ['cannot be listed', problem(500, 'Internal Server Error', 'database unavailable'), 'Could not list the environments of project "web": database unavailable'],
    ['are none', [], 'Create an environment first or specify --environment-id directly'],
  ] satisfies [string, MockRoute, string][]) {
    test(`environments that ${name} start nothing`, async () => {
      const result = await run([...image, '-p', '7'], confined({ ...visible, 'GET /projects/7/environments': answer }))
      expect(result.stdout + result.stderr).toContain(reason)
      expect(deploys(result)).toEqual([])
      expect(result.exitCode).toBe(1)
    })
  }

  test('a project answer without an ID starts nothing', async () => {
    const result = await run([...image, '-p', '7'], confined({ 'GET /projects/7': { name: 'web' } }))
    expect(result.stdout + result.stderr).toContain('Unexpected project response format')
    expect(deploys(result)).toEqual([])
    expect(result.exitCode).toBe(1)
  })

  test('an --environment-id that is not a whole number starts nothing', async () => {
    const result = await run([...image, '-p', '7', '--environment-id', '9abc'])
    expect(result.error?.message).toContain('--environment-id must be a whole number')
    expect(deploys(result)).toEqual([])
  })
})

test('a project a key lacks the permission to look up is not said to be out of its scope', async () => {
  const refused = problem(403, 'Insufficient Permissions', 'This operation requires projects:read')
  for (const args of [[...image, '-p', 'web'], ['deploy', '-p', 'web', '--yes']]) {
    const result = await run(args, confined({ 'GET /projects/by-slug/web': refused }))
    const printed = result.stdout + result.stderr
    expect(printed).toContain('the server refused it (This operation requires projects:read)')
    expect(printed).not.toContain("the API key's scope")
    expect(deploys(result)).toEqual([])
    expect(result.exitCode).toBe(1)
  }
})

describe('an --environment that is all digits', () => {
  test('is not taken for an ID by a key that only lacks the permission to list', async () => {
    // Its project can have an environment named "9" with another ID.
    const refused = problem(403, 'Insufficient Permissions', 'This operation requires environments:read')
    const routes = confined({ 'GET /projects/7/environments': refused })
    const named = await run([...image, '-p', '7', '--environment', '9'], routes)
    expect(named.stdout + named.stderr).toContain('--environment-id')
    expect(named.stdout + named.stderr).toContain('the server refused it (This operation requires environments:read)')
    expect(named.stdout + named.stderr).not.toContain("the API key's scope")
    expect(deploys(named)).toEqual([])
    expect(named.exitCode).toBe(1)
    const byId = await run([...image, '-p', '7', '--environment-id', '9'], routes)
    expect(deploys(byId)).toEqual(['POST /projects/7/environments/9/deploy/image'])
  })
})

describe('the console link of a finished deployment', () => {
  const readable = confined({ 'GET /projects/7': { id: 7, slug: 'web', name: 'web' } })
  for (const args of [image, ['deploy:static', '--path', '.', '--yes']]) {
    test(`${args[0]}: is there when the project's slug is known, never made of its ID`, async () => {
      const target = [...args.map((arg) => (arg === '.' ? site : arg)), '-p', '7', '--environment-id', '9']
      expect(await drawn(target, readable)).toContain('/projects/web/deployments')
      const text = await drawn(target)
      expect(text).toContain('Deployment completed successfully')
      expect(text).not.toContain('Dashboard')
    })
  }
})

describe('where to follow a deployment in the background', () => {
  const args = [...image, '-p', '7', '--environment-id', '9', '--no-wait']

  test('is a command the key can run, by the ID it named the project by', async () => {
    const started = await run(args)
    expect(started.stdout).toContain('temps deployments status --project 7 --deployment-id 42')
    const status = await run(['deployments', 'status', '--project', '7', '--deployment-id', '42', '--json'])
    expect(status.error).toBeUndefined()
    expect(status.requests).toEqual(['GET /projects/7/deployments/42'])
  })

  test('names the project by ID when the key may read it, but not by its slug', async () => {
    const started = await run(args, confined({ 'GET /projects/7': { id: 7, slug: 'web', name: 'web' } }))
    expect(started.stdout).toContain('temps deployments status --project 7 --deployment-id 42')
  })

  test('deployments status says a refusal is one', async () => {
    const status = await run(
      ['deployments', 'status', '--project', '7', '--deployment-id', '42'],
      confined({ 'GET /projects/7/deployments/42': outOfScope }),
    )
    expect(status.error?.message).toContain('Could not read deployment #42: This API key is confined')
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
    expect(background.stdout).toContain('temps deployments status --project 7 --deployment-id 42')
    expect(background.exitCode).toBe(0)
  })

  test('deploy:local-image exits 3 too, 1 when the deployment failed, and 1 when the build did', async () => {
    const bin = join(site, 'bin')
    await mkdir(bin, { recursive: true })
    // The only things the command asks Docker for. A real `docker` is never run.
    await writeFile(
      join(bin, 'docker'),
      '#!/bin/sh\ncase "$1" in\n  build) echo "no such base image" >&2; exit 1 ;;\n  image) echo 5 ;;\n  save) printf image ;;\n  *) exit 64 ;;\nesac\n',
      { mode: 0o755 },
    )
    const upload = 'POST /projects/7/environments/9/deploy/image-upload'
    const deployed = (status: MockRoute) =>
      confined({ [upload]: { id: 42, slug: 'd-42' }, 'GET /projects/7/deployments/42': status })
    const target = ['--yes', '-p', '7', '--environment-id', '9']
    const existing = ['deploy:local-image', '--image', 'shop:local', '--no-build', ...target]
    const path = process.env.PATH
    process.env.PATH = `${bin}${delimiter}${path}`
    try {
      const refused = await run(existing, deployed(outOfScope))
      expect(refused.error).toBeUndefined()
      expect(deploys(refused)).toHaveLength(1)
      expect(refused.exitCode).toBe(3)
      expect((await run(existing, deployed({ id: 42, status: 'failed' }))).exitCode).toBe(1)
      const completed = deployed({ id: 42, status: 'completed' })
      expect((await run(existing, completed)).exitCode).toBe(0)
      expect((await run([...existing, '--no-wait'], completed)).stdout).toContain('temps deployments status --project 7 --deployment-id 42')
      const text = await drawn(existing, completed)
      expect(text).toContain('Deployment completed successfully')
      expect(text).not.toContain('Dashboard')

      await writeFile(join(site, 'Dockerfile'), 'FROM missing\n')
      const build = ['deploy:local-image', '--dockerfile', join(site, 'Dockerfile'), '--context', site, ...target]
      const unbuilt = await run(build, deployed({ id: 42, status: 'completed' }))
      expect(unbuilt.stdout + unbuilt.stderr).toContain('Docker build failed')
      expect(unbuilt.stdout + unbuilt.stderr).toContain('no such base image')
      expect(deploys(unbuilt)).toEqual([])
      expect(unbuilt.exitCode).toBe(1)
    } finally {
      process.env.PATH = path
    }
  })

  test('drop exits 3 too, and keeps the project it created', async () => {
    const candidate = { preset: 'static', label: 'Static', directory: '.', confidence: 'high', reason: 'index.html', isStatic: true }
    const status = (answer: MockRoute) => ({
      'POST /drop/inspect': { suggestedName: 'web', candidates: [candidate] },
      'POST /projects': { id: 7, slug: 'web' },
      'GET /projects/7/environments': [{ id: 9, name: 'production' }],
      'POST /projects/7/upload/static': { id: 5 },
      'POST /projects/7/environments/9/deploy/static': { id: 42, slug: 'web-1' },
      'GET /projects/7/deployments/42': answer,
    })
    const refused = await run(['drop', site], status(outOfScope))
    expect(refused.error).toBeUndefined()
    expect(refused.requests).toContain('GET /projects/7/deployments/42')
    expect(refused.requests.filter((request) => request.startsWith('DELETE'))).toEqual([])
    expect(refused.exitCode).toBe(3)
    expect((await run(['drop', site], status({ id: 42, status: 'failed' }))).exitCode).toBe(1)
  })
})
