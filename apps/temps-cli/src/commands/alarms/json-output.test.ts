// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { afterAll, beforeAll, beforeEach, describe, expect, test } from 'bun:test'
import { mkdtemp, rm } from 'node:fs/promises'
import { tmpdir } from 'node:os'
import { join } from 'node:path'

// `--json` output is consumed by scripts (`| jq`, `JSON.parse`), so stdout
// must hold the JSON document and nothing else: no banner, spinner, "Using
// project ..." line or maturity notice. These run the real CLI as a
// subprocess so everything printed on the way (hooks, project resolution,
// spinners) is covered, not just the command's final `json()` call.
const CLI_ENTRY = join(import.meta.dir, '../../index.ts')

const SUMMARY = {
  total_active: 3,
  firing: 2,
  acknowledged: 1,
  critical: 2,
  warning: 1,
  by_type: { container_restart: 3 },
  by_age: { last_24h: 1, from_1d_to_7d: 0, older_than_7d: 2 },
  since: null,
}

let server: ReturnType<typeof Bun.serve>
let home: string
let requests: { method: string; path: string; query: string; body: unknown }[] = []

beforeAll(async () => {
  home = await mkdtemp(join(tmpdir(), 'temps-alarms-json-test-'))
  server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    async fetch(request) {
      const url = new URL(request.url)
      const body = request.method === 'POST' ? await request.json() : undefined
      requests.push({ method: request.method, path: url.pathname, query: url.search, body })
      if (url.pathname.endsWith('/v1/platform/feature-maturity')) {
        // A non-stable feature, so any maturity notice would be printed.
        return Response.json([
          { key: 'web-analytics', maturity: 'beta', reason: 'Synthetic.', docs_path: '/docs/x' },
        ])
      }
      if (url.pathname.endsWith('/projects/by-slug/demo-app')) {
        return Response.json({ id: 7, slug: 'demo-app', name: 'demo-app' })
      }
      if (url.pathname.endsWith('/projects/7/alarms/summary')) {
        return Response.json(SUMMARY)
      }
      if (url.pathname.endsWith('/projects/7/alarms/bulk')) {
        return Response.json({ action: 'resolve', updated: 2, updated_ids: [4, 5], skipped: 0, remaining: 0 })
      }
      if (url.pathname.endsWith('/projects/7/alarms')) {
        return Response.json({ items: [], total: 0, page: 1, page_size: 20 })
      }
      return Response.json({ title: 'Not Found', status: 404 }, { status: 404 })
    },
  })
})

afterAll(async () => {
  await server.stop(true)
  await rm(home, { recursive: true, force: true })
})

beforeEach(() => {
  requests = []
})

async function runCli(
  args: string[],
  env: Record<string, string> = {},
): Promise<{ exitCode: number; stdout: string; stderr: string }> {
  const child = Bun.spawn(['bun', CLI_ENTRY, ...args], {
    stdin: 'ignore',
    stdout: 'pipe',
    stderr: 'pipe',
    cwd: home,
    env: {
      ...process.env,
      HOME: home,
      TEMPS_API_URL: `http://127.0.0.1:${server.port}`,
      TEMPS_API_TOKEN: 'test-token',
      TEMPS_PROJECT: '',
      ...env,
    },
  })
  const [stdout, stderr, exitCode] = await Promise.all([
    new Response(child.stdout).text(),
    new Response(child.stderr).text(),
    child.exited,
  ])
  return { exitCode, stdout, stderr }
}

describe('alarms --json writes only the JSON document to stdout', () => {
  test('summary, with the project resolved from the environment', async () => {
    const { exitCode, stdout, stderr } = await runCli(['alarms', 'summary', '--json'], {
      TEMPS_PROJECT: 'demo-app',
    })

    expect(stderr).not.toContain('Error')
    expect(exitCode).toBe(0)
    // Parses as a whole: nothing before or after the document.
    expect(JSON.parse(stdout)).toEqual(SUMMARY)
    expect(stdout).not.toContain('Using project')
    expect(stdout).not.toContain('TEMPS CLI')
  })

  test('summary --since passes the window to the API', async () => {
    const { exitCode, stdout } = await runCli(['alarms', 'summary', '-p', 'demo-app', '--since', '24h', '--json'])

    expect(exitCode).toBe(0)
    expect(JSON.parse(stdout).by_age).toEqual(SUMMARY.by_age)
    const summary = requests.find((r) => r.path.endsWith('/alarms/summary'))
    expect(summary?.query).toBe('?since=24h')
  })

  test('list --since --older-than', async () => {
    const { exitCode, stdout } = await runCli([
      'alarms', 'list', '--project-id', '7', '--since', '30d', '--older-than', '7d', '--json',
    ])

    expect(exitCode).toBe(0)
    expect(JSON.parse(stdout)).toEqual({ items: [], total: 0, page: 1, page_size: 20 })
    const list = requests.find((r) => r.path.endsWith('/projects/7/alarms'))
    const query = new URLSearchParams(list?.query)
    expect(query.get('since')).toBe('30d')
    expect(query.get('older_than')).toBe('7d')
  })

  test('resolve --all --older-than clears a backlog by filter', async () => {
    const { exitCode, stdout } = await runCli([
      'alarms', 'resolve', '--all', '--older-than', '7d', '--type', 'container_restart', '--project-id', '7', '--json',
    ])

    expect(exitCode).toBe(0)
    expect(JSON.parse(stdout)).toEqual({ action: 'resolve', updated: 2, skipped: 0, remaining: 0, updated_ids: [4, 5] })
    const bulk = requests.find((r) => r.path.endsWith('/alarms/bulk'))
    expect(bulk?.body).toEqual({ action: 'resolve', filter: { alarm_type: 'container_restart', older_than: '7d' } })
  })

  test('a validation error leaves stdout empty and explains on stderr', async () => {
    const { exitCode, stdout, stderr } = await runCli([
      'alarms', 'summary', '--project-id', '7', '--since', 'yesterday', '--json',
    ])

    expect(exitCode).not.toBe(0)
    expect(stdout).toBe('')
    expect(stderr).toContain('--since')
    expect(requests.some((r) => r.path.includes('/alarms'))).toBe(false)
  })
})
