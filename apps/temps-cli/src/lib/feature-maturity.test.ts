// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, afterEach, beforeEach, describe, expect, test } from 'bun:test'
import { Command } from 'commander'
import { closeSync, existsSync, mkdirSync, mkdtempSync, openSync, readdirSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { basename, dirname, join } from 'node:path'
import {
  __resetMaturityNotices,
  announceCommandMaturity,
  maturityCommandName,
  maturityNotice,
  topLevelCommandName,
  type FeatureMaturity,
} from './feature-maturity'
import { MAX_SERVERS, maturityCachePath, recallMaturity, REMEMBER_MS, rememberMaturity } from './feature-maturity-cache'
import { getProjects } from '../api/sdk.gen.js'
import { MAX_JSON_INPUT_BYTES } from './json-edit'
import { runWithApi } from './mock-api'

const registry: FeatureMaturity[] = [
  {
    key: 'web-analytics',
    maturity: 'beta',
    reason: 'Analytics is still being hardened.',
    docs_path: 'https://temps.sh/docs/feature-maturity',
  },
  {
    key: 'project-groups',
    maturity: 'experimental',
    reason: 'Projects that group services are new.',
    docs_path: 'https://temps.sh/docs/feature-maturity',
  },
  {
    key: 'console-core',
    maturity: 'stable',
    reason: 'Stable.',
    docs_path: 'https://temps.sh/docs/feature-maturity',
  },
]

describe('CLI feature maturity notices', () => {
  test('formats a notice from the server registry', () => {
    const notice = maturityNotice('analytics', registry)
    expect(notice).toContain('[temps] Beta: analytics')
    expect(notice).toContain('Analytics is still being hardened.')
    expect(notice).toContain('https://temps.sh/docs/feature-maturity')
  })

  test('does not warn for unregistered command groups', () => {
    expect(maturityNotice('projects', registry)).toBeUndefined()
  })

  test('resolves a nested action to its top-level command group', () => {
    const root = new Command('temps')
    const analytics = root.command('analytics')
    const overview = analytics.command('overview')
    expect(topLevelCommandName(overview, root)).toBe('analytics')
  })

  test('marks projects (groups), imports, template creation and hosting as experimental', () => {
    const root = new Command('temps')
    const templates = root.command('templates')
    const create = templates.command('create')
    const list = templates.command('list')
    const projects = root.command('projects')
    const hosting = projects.command('hosting')
    const show = projects.command('show')
    const groups = root.command('project-groups')
    const varsSet = groups.command('vars').command('set')
    const inst = root.command('instantiations').command('list')

    expect(maturityCommandName(create, root)).toBe('templates create')
    expect(maturityCommandName(hosting, root)).toBe('projects hosting')
    expect(maturityCommandName(varsSet, root)).toBe('project-groups')
    expect(maturityCommandName(inst, root)).toBe('instantiations')
    for (const command of [create, hosting, varsSet, inst]) {
      const notice = maturityNotice(maturityCommandName(command, root), registry)
      expect(notice).toContain('Experimental')
    }
    // Their neighbours are not affected.
    expect(maturityNotice(maturityCommandName(list, root), registry)).toBeUndefined()
    expect(maturityNotice(maturityCommandName(show, root), registry)).toBeUndefined()
  })
})

describe('the request behind the notice', () => {
  const savedHome = process.env.HOME
  const homes = mkdtempSync(join(tmpdir(), 'temps-maturity-'))
  // What one test remembers must not answer for the next, or touch a real home.
  beforeEach(() => void (process.env.HOME = mkdtempSync(join(homes, 'home-'))))
  afterEach(() => {
    __resetMaturityNotices()
    if (savedHome === undefined) delete process.env.HOME
    else process.env.HOME = savedHome
  })
  afterAll(() => rmSync(homes, { recursive: true, force: true }))

  const REGISTRY = 'GET /v1/platform/feature-maturity'
  /** Run `argv` in a program whose every action reads the projects, as `run()` would. */
  const runAnnounced = (argv: string[], answer: unknown = registry, apiUrl?: string) =>
    runWithApi(
      (program) => {
        program.hook('preAction', async (root, action) => announceCommandMaturity(action, root))
        // No setupClient() here: the hook leaves the client ready.
        const act = async () => void (await getProjects({ throwOnError: true }))
        program.command('projects').command('list').action(act)
        program.command('analytics').command('overview').action(act)
        program.command('setup').action(() => {})
      },
      argv,
      { [REGISTRY]: answer, 'GET /projects': { projects: [] } },
      { apiUrl },
    )

  test('is not made for a command that can have no notice', async () => {
    const run = await runAnnounced(['projects', 'list'])
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual(['GET /projects'])
    expect(run.stderr).toBe('')
  })

  test('is made before a command that can, and the notice comes first', async () => {
    const run = await runAnnounced(['analytics', 'overview'])
    expect(run.error).toBeUndefined()
    expect(run.requests).toEqual([REGISTRY, 'GET /projects'])
    expect(run.stderr).toContain('[temps] Beta: analytics')
  })

  test('never fails the command, whatever it answers', async () => {
    for (const answer of [{}, null, new Response('not found', { status: 404 })]) {
      const run = await runAnnounced(['analytics', 'overview'], answer)
      expect(run.error).toBeUndefined()
      expect(run.requests).toEqual([REGISTRY, 'GET /projects'])
      expect(run.stderr).toBe('')
    }
  })

  test('is never made during setup', async () => {
    expect((await runAnnounced(['setup'])).requests).toEqual([])
  })

  /** The address `runWithApi` answers at, unless a test names another. */
  const SERVER = 'http://127.0.0.1:9/api'
  const cachePath = (server = SERVER) => maturityCachePath(server)!

  /** Like the next `temps` process: nothing is announced yet, the file is still there. */
  const nextRun = (argv: string[], answer?: unknown, apiUrl?: string) => {
    __resetMaturityNotices()
    return runAnnounced(argv, answer, apiUrl)
  }

  test('is made once a day, and the notice is printed every time', async () => {
    const first = await nextRun(['analytics', 'overview'])
    const second = await nextRun(['analytics', 'overview'])
    expect(first.requests).toEqual([REGISTRY, 'GET /projects'])
    expect(second.requests).toEqual(['GET /projects'])
    expect(second.stderr).toBe(first.stderr)
    expect(second.stderr).toContain('[temps] Beta: analytics')
  })

  test("never shows one server's notice for another", async () => {
    await nextRun(['analytics', 'overview'], registry, 'http://127.0.0.1:9')
    const stable = registry.map((feature) => ({ ...feature, maturity: 'stable' as const }))
    const other = await nextRun(['analytics', 'overview'], stable, 'http://127.0.0.1:7')
    expect(other.requests).toEqual([REGISTRY, 'GET /projects'])
    expect(other.stderr).toBe('')
    // Both are remembered, the one without notices too.
    expect((await nextRun(['analytics', 'overview'], undefined, 'http://127.0.0.1:7')).requests).toEqual(['GET /projects'])
    expect((await nextRun(['analytics', 'overview'], undefined, 'http://127.0.0.1:9')).stderr).toContain('Beta')
  })

  test('an answer that is no registry is asked for again', async () => {
    await nextRun(['analytics', 'overview'], new Response('not found', { status: 404 }))
    expect(existsSync(cachePath())).toBe(false)
    expect((await nextRun(['analytics', 'overview'])).stderr).toContain('Beta')
    // A list of something else, which must not be kept as "nothing is beta".
    rmSync(cachePath())
    await nextRun(['analytics', 'overview'], [{ maturity: 'stable' }])
    expect(existsSync(cachePath())).toBe(false)
  })

  test('a registry without a notice is remembered', async () => {
    await nextRun(['analytics', 'overview'], [])
    expect((await nextRun(['analytics', 'overview'])).requests).toEqual(['GET /projects'])
  })

  test('a damaged file, or one that cannot be written, only costs the request', async () => {
    mkdirSync(dirname(cachePath()), { recursive: true })
    const entry = (features: unknown, padding = '') => JSON.stringify({ fetchedAt: Date.now(), features, padding })
    const tooLarge = entry([], ' '.repeat(MAX_JSON_INPUT_BYTES))
    for (const content of ['', '{', '[]', 'null', '{"fetchedAt":"x","features":[]}', entry('x'), entry([1]), tooLarge]) {
      writeFileSync(cachePath(), content)
      const run = await nextRun(['analytics', 'overview'])
      const shown = content.slice(0, 80)
      expect({ shown, error: run.error, requests: run.requests }).toEqual({ shown, error: undefined, requests: [REGISTRY, 'GET /projects'] })
    }
    // `.temps` is a file here, so nothing can be written below it.
    process.env.HOME = mkdtempSync(join(homes, 'blocked-'))
    writeFileSync(join(process.env.HOME, '.temps'), '')
    const run = await nextRun(['analytics', 'overview'])
    expect(run.error).toBeUndefined()
    expect(run.stderr).toContain('Beta')
  })

  test('a command that is reading the file keeps the answer it opened', async () => {
    await rememberMaturity(SERVER, registry)
    const reading = openSync(cachePath(), 'r')
    try {
      await rememberMaturity(SERVER, [])
      expect(JSON.parse(readFileSync(reading, 'utf8')).features).toHaveLength(2)
      expect(await recallMaturity(SERVER)).toEqual([])
    } finally {
      closeSync(reading)
    }
  })

  test('commands running at the same time never undo each other or leave a file behind', async () => {
    const command = `
      const { rememberMaturity, maturityCachePath } = await import(${JSON.stringify(join(import.meta.dir, 'feature-maturity-cache.ts'))})
      const registry = [{ key: 'web-analytics', maturity: 'beta', reason: 'x'.repeat(20_000), docs_path: 'd' }]
      for (let i = 0; i < 30; i++) {
        await rememberMaturity('https://' + (i % 5) + '.example.test/api', registry)
        JSON.parse(await Bun.file(maturityCachePath('https://' + (i % 5) + '.example.test/api')).text())
      }`
    const running = Array.from({ length: 4 }, () => Bun.spawn([process.execPath, '-e', command], { env: { ...process.env }, stderr: 'pipe' }))
    const ended = await Promise.all(running.map(async (child) => ({ stderr: await new Response(child.stderr).text(), code: await child.exited })))
    expect(ended).toEqual(running.map(() => ({ stderr: '', code: 0 })))
    // Every server is still remembered, whoever wrote last, and nothing else is left.
    const files = Array.from({ length: 5 }, (_, i) => basename(cachePath(`https://${i}.example.test/api`)))
    expect(readdirSync(dirname(cachePath())).sort()).toEqual(files.sort())
  }, 30_000)

  test('an answer that arrives late does not replace a newer one', async () => {
    const now = Date.now()
    await rememberMaturity(SERVER, registry, now)
    await rememberMaturity(SERVER, [], now - 1_000)
    expect(await recallMaturity(SERVER)).not.toEqual([])
    await rememberMaturity(SERVER, [], now)
    expect(await recallMaturity(SERVER)).toEqual([])
  })

  test('without a home directory nothing is written', async () => {
    const savedProfile = process.env.USERPROFILE
    const cwd = process.cwd()
    const empty = mkdtempSync(join(homes, 'cwd-'))
    try {
      process.chdir(empty)
      delete process.env.HOME
      delete process.env.USERPROFILE
      const run = await nextRun(['analytics', 'overview'])
      expect(run.error).toBeUndefined()
      expect(run.stderr).toContain('Beta')
      expect(readdirSync(empty)).toEqual([])
    } finally {
      process.chdir(cwd)
      if (savedProfile !== undefined) process.env.USERPROFILE = savedProfile
    }
  })

  test('is remembered for a day, for a limited number of servers, and holds no credential', async () => {
    const now = Date.now()
    const a = 'https://a.example.test/api'
    await rememberMaturity('https://user:secret@a.example.test/api/?token=secret', registry, now)
    expect((await recallMaturity(a, now + REMEMBER_MS - 1))?.map((feature) => feature.key)).toEqual(['web-analytics', 'project-groups'])
    expect(await recallMaturity(a, now + REMEMBER_MS)).toBeUndefined()
    expect(await recallMaturity(a, now - 1)).toBeUndefined()
    expect(readFileSync(cachePath(a), 'utf8')).not.toContain('secret')
    expect(statSync(cachePath(a)).mode & 0o777).toBe(0o600)

    utimesSync(cachePath(a), new Date(now - 60_000), new Date(now - 60_000))
    for (let i = 1; i <= MAX_SERVERS; i++) await rememberMaturity(`https://${i}.example.test/api`, registry, now)
    expect(readdirSync(dirname(cachePath(a)))).toHaveLength(MAX_SERVERS)
    expect(existsSync(cachePath(a))).toBe(false)
    expect(existsSync(cachePath(`https://${MAX_SERVERS}.example.test/api`))).toBe(true)
  })
})
