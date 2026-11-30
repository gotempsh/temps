// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

/**
 * Drives the `metrics` commands against a stubbed `fetch`: `--project` takes
 * a slug or a numeric project ID, and every subcommand sends the same
 * `project_id` for both forms.
 */

import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test'
import { Command } from 'commander'
import { registerMetricsCommands } from './index.js'

const PROJECT = { id: 42, slug: 'shop-api', name: 'Shop API' }

const realFetch = globalThis.fetch
const savedEnv = { token: process.env.TEMPS_TOKEN, url: process.env.TEMPS_API_URL }
const spies: { mockRestore: () => void }[] = []
let requests: URL[] = []
let printed: string[] = []

/** Slugs the stub server knows; a numeric slug can shadow an ID. */
let slugs: Record<string, typeof PROJECT> = {}
/** Buckets the stub metrics endpoint returns. */
let buckets: Record<string, unknown>[] = []

beforeEach(() => {
  requests = []
  printed = []
  slugs = { [PROJECT.slug]: PROJECT }
  buckets = []
  process.env.TEMPS_TOKEN = 'tk_test'
  process.env.TEMPS_API_URL = 'http://temps.test'
  globalThis.fetch = (async (input: string | URL | Request, init?: RequestInit) => {
    const request = new Request(input, init)
    const url = new URL(request.url)
    requests.push(url)
    const path = url.pathname
    const bySlug = path.match(/\/projects\/by-slug\/([^/]+)$/)
    if (bySlug) {
      const project = slugs[decodeURIComponent(bySlug[1]!)]
      return project
        ? Response.json(project)
        : Response.json({ title: 'Not Found', status: 404, detail: 'no such project' }, { status: 404 })
    }
    const byId = path.match(/\/projects\/(\d+)$/)
    if (byId) {
      return Number(byId[1]) === PROJECT.id
        ? Response.json(PROJECT)
        : Response.json({ title: 'Not Found', status: 404, detail: `Project ${byId[1]} not found` }, { status: 404 })
    }
    if (path.endsWith('/otel/metrics')) return Response.json({ data: buckets, count: buckets.length })
    if (path.includes('/otel/metric-names/')) return Response.json({ names: ['app.auth.failures'] })
    if (path.endsWith('/otel/metric-label-keys')) return Response.json({ keys: ['http.route'] })
    if (path.endsWith('/otel/metric-label-values')) return Response.json({ values: ['/health'] })
    return new Response('no route', { status: 599 })
  }) as typeof fetch
  const capture = (...args: unknown[]) => {
    printed.push(args.map(String).join(' '))
  }
  spies.push(spyOn(console, 'log').mockImplementation(capture))
  spies.push(spyOn(console, 'warn').mockImplementation(capture))
  spies.push(spyOn(console, 'error').mockImplementation(capture))
})

afterEach(() => {
  globalThis.fetch = realFetch
  for (const s of spies.splice(0)) s.mockRestore()
  if (savedEnv.token === undefined) delete process.env.TEMPS_TOKEN
  else process.env.TEMPS_TOKEN = savedEnv.token
  if (savedEnv.url === undefined) delete process.env.TEMPS_API_URL
  else process.env.TEMPS_API_URL = savedEnv.url
})

async function run(...argv: string[]) {
  const program = new Command()
  program.exitOverride()
  registerMetricsCommands(program)
  await program.parseAsync(['metrics', ...argv], { from: 'user' })
}

/** The `project_id` the command sent to the metrics endpoint. */
function sentProjectId(): string | null {
  const call = requests.find((u) => u.pathname.includes('/otel/metric'))
  if (!call) return null
  const fromPath = call.pathname.match(/\/otel\/metric-names\/(\d+)$/)
  return fromPath ? fromPath[1]! : call.searchParams.get('project_id')
}

describe('metrics --project', () => {
  const commands: [string, string[]][] = [
    ['query', ['query', '--metric-name', 'app.auth.failures', '--json']],
    ['names', ['names', '--json']],
    ['label-keys', ['label-keys', '--metric-name', 'app.auth.failures', '--json']],
    ['label-values', ['label-values', '--metric-name', 'app.auth.failures', '--label-key', 'http.route', '--json']],
  ]

  for (const [name, argv] of commands) {
    test(`${name} accepts a slug`, async () => {
      await run(...argv, '-p', PROJECT.slug)
      expect(sentProjectId()).toBe(String(PROJECT.id))
    })

    test(`${name} accepts a numeric project ID`, async () => {
      await run(...argv, '-p', String(PROJECT.id))
      expect(sentProjectId()).toBe(String(PROJECT.id))
    })
  }

  test('a numeric value that is also a slug means that slug', async () => {
    slugs['42'] = { id: 7, slug: '42', name: 'Numeric slug' }
    await run('query', '--metric-name', 'app.auth.failures', '--json', '-p', '42')
    expect(sentProjectId()).toBe('7')
  })

  test('an unknown project ID fails before querying metrics', async () => {
    await expect(run('query', '--metric-name', 'x', '--json', '-p', '999')).rejects.toThrow(/999/)
    expect(sentProjectId()).toBeNull()
  })

  test('the help names both accepted forms', () => {
    const program = new Command()
    registerMetricsCommands(program)
    const metrics = program.commands.find((c) => c.name() === 'metrics')!
    for (const sub of metrics.commands) {
      const project = sub.options.find((o) => o.long === '--project')
      expect(project?.description).toMatch(/slug.*numeric.*ID/i)
    }
  })
})

describe('metrics query table', () => {
  const bucket = {
    bucket: '2026-01-01T00:00:00Z',
    avg_value: 0.1,
    min_value: 0.01,
    max_value: 2,
    count: 10,
    value: 0.875,
    quantiles: [[0.95, 0.875]],
  }

  test('shows the requested aggregation next to the avg/min/max columns', async () => {
    buckets = [bucket]
    await run('query', '-p', PROJECT.slug, '--metric-name', 'http.server.duration', '--aggregation', 'p95')
    const out = printed.join('\n')
    expect(out).toContain('p95')
    expect(out).toContain('0.8750')
  })

  test('shows n/a for a quantile the server could not locate, not the mean', async () => {
    buckets = [{ ...bucket, value: 0.1, quantiles: [] }]
    await run('query', '-p', PROJECT.slug, '--metric-name', 'http.server.duration', '--aggregation', 'p95')
    const out = printed.join('\n')
    expect(out).toContain('n/a')
  })

  test('shows value for a non-quantile aggregation', async () => {
    buckets = [{ ...bucket, value: 12.5, quantiles: [] }]
    await run('query', '-p', PROJECT.slug, '--metric-name', 'http.server.duration', '--aggregation', 'sum')
    expect(printed.join('\n')).toContain('12.5000')
  })

  test('adds no extra column for the default avg', async () => {
    buckets = [bucket]
    await run('query', '-p', PROJECT.slug, '--metric-name', 'http.server.duration')
    expect(printed.join('\n')).not.toContain('0.8750')
  })
})
