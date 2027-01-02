// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * `temps drop` with an API key limited to one project. The server lets such a
 * key inspect an archive, read its project and deploy into it, and refuses it
 * (HTTP 403) a project lookup by name and a change of build settings.
 */

import { afterAll, beforeAll, expect, test } from 'bun:test'
import { mkdtemp, rm, writeFile } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { registerDeployCommands } from './index.js'
import { runWithApi, type MockRoute, type MockRun } from '../../lib/mock-api.js'

const problem = (status: number, title: string, detail: string) => () =>
  Response.json({ title, detail }, { status, headers: { 'content-type': 'application/problem+json' } })
const outOfScope = problem(403, 'API Key Scope Denied', 'This API key is confined to project 7')

const candidate = {
  preset: 'nodejs', label: 'Node.js', directory: '.', confidence: 'high', reason: 'package.json', isStatic: false,
}
const project = { id: 7, slug: 'web', name: 'web', source_type: 'uploaded_source', directory: '.', preset: 'nodejs' }

/** The API as a key confined to project 7 sees it. */
const confined = (extra: Record<string, MockRoute> = {}): Record<string, MockRoute> => ({
  'POST /drop/inspect': { suggestedName: 'web', candidates: [candidate] },
  'GET /projects/by-slug/web': outOfScope,
  'GET /projects/7': project,
  'GET /projects/8': outOfScope,
  'POST /projects/7/settings': outOfScope,
  'GET /projects/7/environments': [{ id: 9, name: 'production' }, { id: 10, name: 'staging' }],
  'POST /projects/7/environments/10/deploy/source': { id: 42, slug: 'web-1', state: 'pending' },
  'GET /projects/7/deployments/42': { id: 42, status: 'completed' },
  'GET /projects/7/deployments/42/jobs': { jobs: [] },
  ...extra,
})

let source: string
beforeAll(async () => {
  source = await mkdtemp(join(tmpdir(), 'temps-project-key-drop-'))
  await writeFile(join(source, 'package.json'), '{}')
})
afterAll(async () => {
  await rm(source, { recursive: true, force: true })
})

const drop = (args: string[], routes = confined()): Promise<MockRun> =>
  runWithApi(registerDeployCommands, ['drop', source, ...args], routes)
/** Every change it asked for, without the query (an upload's ID is random). */
const wrote = (result: MockRun) =>
  result.requests
    .filter((request) => !request.startsWith('GET ') && request !== 'POST /drop/inspect')
    .map((request) => request.split('?')[0])

test('deploys into the project it is limited to, named by ID', async () => {
  const result = await drop(['--project', '7', '--environment', 'staging'])
  expect(result.error).toBeUndefined()
  expect(wrote(result)).toEqual(['POST /projects/7/environments/10/deploy/source'])
  expect(result.exitCode).toBe(0)
})

test('a project name is refused by the scope, not "not found", and says to pass the ID', async () => {
  const result = await drop(['--project', 'web'])
  const message = String(result.error)
  expect(message).toContain('Could not look up project "web"')
  expect(message).toContain("the API key's scope does not allow it (This API key is confined to project 7)")
  expect(message).toContain('numeric ID with --project')
  expect(message).not.toContain('not found')
  expect(wrote(result)).toEqual([])
})

test('another project is refused, without advice to pass the ID that was passed', async () => {
  const result = await drop(['--project', '8'])
  const message = String(result.error)
  expect(message).toContain('Could not look up project "8"')
  expect(message).toContain('confined to project 7')
  expect(message).not.toContain('numeric ID')
  expect(wrote(result)).toEqual([])
})

test('an archive the project is not configured to build says what differs and starts nothing', async () => {
  const result = await drop(
    ['--project', '7'],
    confined({ 'GET /projects/7': { ...project, preset: 'dockerfile' } })
  )
  const message = String(result.error)
  expect(message).toContain('preset dockerfile → nodejs')
  expect(message).toContain('this API key may not change that')
  expect(message).toContain('--preset and --directory')
  expect(wrote(result)).toEqual(['POST /projects/7/settings'])
})

test('a build directory stored in an older spelling is the same one, and asks for no change', async () => {
  const stored = { 'GET /projects/7': { ...project, directory: '/' } }
  const result = await drop(['--project', '7', '--environment', 'staging'], confined(stored))
  expect(result.error).toBeUndefined()
  expect(wrote(result)).toEqual(['POST /projects/7/environments/10/deploy/source'])
})

test('the preset the project builds with is kept when the archive offers another one first', async () => {
  const mixed = {
    'POST /drop/inspect': {
      suggestedName: 'web',
      candidates: [{ ...candidate, preset: 'nixpacks-php', label: 'PHP' }, candidate],
    },
  }
  const result = await drop(['--project', '7', '--environment', 'staging'], confined(mixed))
  expect(result.error).toBeUndefined()
  expect(wrote(result)).toEqual(['POST /projects/7/environments/10/deploy/source'])
})

test('a key that may not list environments is told so, not that the environment is missing', async () => {
  const denied = {
    'GET /projects/7/environments': problem(403, 'Insufficient Permissions', 'requires environments:read'),
  }
  for (const args of [[], ['--environment', 'production']]) {
    const result = await drop(['--project', '7', ...args], confined(denied))
    const message = String(result.error)
    expect(message).toContain('Could not list the environments of project "web"')
    expect(message).toContain('requires environments:read')
    expect(message).not.toContain('has no environment')
    expect(wrote(result)).toEqual([])
  }
})

test('any other failure to list environments is reported as what it is', async () => {
  const broken = {
    'GET /projects/7/environments': problem(500, 'Internal Server Error', 'the database is away'),
  }
  const result = await drop(['--project', '7'], confined(broken))
  expect(String(result.error)).toContain('the database is away')
  expect(String(result.error)).not.toContain('has no environment')
})

test('a project that is not there, or not visible, says both', async () => {
  const missing = { 'GET /projects/by-slug/web': problem(404, 'Project Not Found', 'no project web') }
  const result = await drop(['--project', 'web'], confined(missing))
  expect(String(result.error)).toContain('Project "web" not found. It does not exist, or you are not a member of it')
})

test('any other failure to look the project up is reported as what it is', async () => {
  const broken = { 'GET /projects/7': problem(500, 'Internal Server Error', 'the database is away') }
  const result = await drop(['--project', '7'], confined(broken))
  expect(String(result.error)).toContain('the database is away')
  expect(String(result.error)).not.toContain('not found')
})
