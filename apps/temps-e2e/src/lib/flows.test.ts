// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { execFileSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import {
  assertNotConsoleFallback,
  isTerminalDeployStatus,
  lastDeploymentOf,
  pollUntil,
  setAnalyticsIdentityMode,
  waitForAppUnavailable,
  waitForHttpReady,
  waitForTlsAppReady,
} from './flows.ts'

describe('isTerminalDeployStatus', () => {
  test('keeps running deployments non-terminal until readiness completes', () => {
    expect(isTerminalDeployStatus('running')).toEqual({ terminal: false, ok: false })
  })

  test('recognizes completed and failed terminal states', () => {
    expect(isTerminalDeployStatus('completed')).toEqual({ terminal: true, ok: true })
    expect(isTerminalDeployStatus('failed')).toEqual({ terminal: true, ok: false })
  })
})

describe('lastDeploymentOf', () => {
  const deployment = { id: 7, status: 'running' } as never

  test('unwraps the deployment from the current response shape', () => {
    expect(lastDeploymentOf({ deployment })).toBe(deployment)
  })

  test('treats a project that has never deployed as null', () => {
    expect(lastDeploymentOf({ deployment: null })).toBeNull()
    expect(lastDeploymentOf({})).toBeNull()
    expect(lastDeploymentOf(undefined)).toBeNull()
  })

  test('still accepts the bare deployment older servers returned', () => {
    expect(lastDeploymentOf(deployment)).toBe(deployment)
  })
})

describe('pollUntil', () => {
  test('waits for an asynchronous result before returning it', async () => {
    let calls = 0
    const result = await pollUntil(
      async () => ++calls,
      (value) => value === 2,
      { timeoutMs: 1000, intervalMs: 1, label: 'asynchronous result' },
    )

    expect(result).toBe(2)
    expect(calls).toBe(2)
  })

  test('reports the last observed state when the deadline expires', async () => {
    await expect(
      pollUntil(async () => [], (value) => value.length === 1, {
        timeoutMs: 100,
        intervalMs: 1,
        label: 'auto-created monitor',
      }),
    ).rejects.toThrow(/auto-created monitor did not converge.*last: \[\]/)
  })
})

describe('waitForAppUnavailable', () => {
  const consoleHtml = '<!doctype html><html><head><title>Temps</title></head></html>'
  const unavailableHtml = '<!doctype html><html><head><title>Service Unavailable</title></head></html>'

  test('waits for a genuine 503 after the application stops serving', async () => {
    let requests = 0
    const server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      fetch() {
        requests++
        return requests === 1
          ? new Response('version A', { status: 200 })
          : new Response(unavailableHtml, { status: 503 })
      },
    })
    try {
      await waitForAppUnavailable({ url: server.url.href, timeoutMs: 2000, intervalMs: 5 })
      expect(requests).toBeGreaterThanOrEqual(2)
    } finally {
      server.stop(true)
    }
  })

  for (const { label, status, body } of [
    { label: 'console HTTP 200', status: 200, body: consoleHtml },
    { label: 'console HTTP 503', status: 503, body: consoleHtml },
    { label: 'application HTTP 200', status: 200, body: 'version A' },
  ]) {
    test(`rejects ${label} as proof of an unavailable application`, async () => {
      const server = Bun.serve({
        hostname: '127.0.0.1',
        port: 0,
        fetch: () => new Response(body, { status }),
      })
      try {
        await expect(
          waitForAppUnavailable({ url: server.url.href, timeoutMs: 200, intervalMs: 5 }),
        ).rejects.toThrow(/expected .*HTTP 503 without the Temps console HTML/)
      } finally {
        server.stop(true)
      }
    })
  }

  test('rejects a transport refusal as proof of an unavailable application', async () => {
    const server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      fetch: () => new Response(unavailableHtml, { status: 503 }),
    })
    const url = server.url.href
    server.stop(true)
    await expect(
      waitForAppUnavailable({ url, timeoutMs: 200, intervalMs: 5 }),
    ).rejects.toThrow(/expected .*HTTP 503 without the Temps console HTML/)
  })
})

describe('app readiness', () => {
  const consoleHtml = '<!doctype html><html><head><title>Temps</title></head></html>'
  // temps-proxy's branded_404 page, as an unrouted application host gets it.
  const unroutedHtml =
    '<!doctype html><html><head><title>404 — No deployment for this host · Temps</title></head></html>'
  const app = { status: 200, body: 'app body' }
  const unrouted = { status: 404, body: unroutedHtml }
  const console200 = { status: 200, body: consoleHtml }

  type Reply = { status: number; body: string }

  /** Serves `replies` in order; the last one repeats. */
  async function serving<T>(replies: Reply[], run: (url: string, requests: () => number) => Promise<T>): Promise<T> {
    let requests = 0
    const server = Bun.serve({
      hostname: '127.0.0.1',
      port: 0,
      fetch() {
        const reply = replies[Math.min(requests++, replies.length - 1)]!
        return new Response(reply.body, { status: reply.status })
      },
    })
    try {
      return await run(server.url.href, () => requests)
    } finally {
      server.stop(true)
    }
  }

  const checks = {
    waitForHttpReady: async (url: string, expectedStatus?: number): Promise<void> => {
      await waitForHttpReady({ url, expectedStatus, timeoutMs: 200, intervalMs: 5 })
    },
    assertNotConsoleFallback: (url: string, expectedStatus?: number) =>
      assertNotConsoleFallback({ url, expectedStatus, timeoutMs: 200, intervalMs: 5 }),
  }

  for (const [name, check] of Object.entries(checks)) {
    test(`${name} accepts the app`, async () => {
      await serving([app], (url) => check(url))
      await serving([{ status: 204, body: '' }], (url) => check(url, 204))
    })

    test(`${name} waits out the 404 of a route that has not propagated`, async () => {
      await serving([unrouted, unrouted, app], async (url, requests) => {
        await check(url)
        expect(requests()).toBe(3)
      })
    })

    for (const status of [401, 403, 404, 500, 503]) {
      test(`${name} rejects HTTP ${status} as proof the app is serving`, async () => {
        await serving([{ status, body: unroutedHtml }], async (url) => {
          await expect(check(url)).rejects.toThrow(new RegExp(`${status}`))
        })
      })
    }

    test(`${name} accepts a 4xx only when the caller declares it`, async () => {
      const notFound = { status: 404, body: 'app says no' }
      await serving([notFound], (url) => check(url, 404))
      await serving([app], async (url) => {
        await expect(check(url, 404)).rejects.toThrow(/200/)
      })
    })
  }

  test('assertNotConsoleFallback rejects the console and names it', async () => {
    await serving([console200], async (url) => {
      await expect(checks.assertNotConsoleFallback(url)).rejects.toThrow(/Temps console fallback \(HTTP 200\)/)
    })
    await serving([unrouted], async (url) => {
      await expect(checks.assertNotConsoleFallback(url)).rejects.toThrow(/an unexpected response \(HTTP 404\)/)
    })
  })

  test('waitForTlsAppReady accepts only the app', async () => {
    const dir = mkdtempSync(join(tmpdir(), 'temps-e2e-tls-'))
    try {
      execFileSync('openssl', [
        'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', '/CN=localhost',
        '-keyout', join(dir, 'key.pem'), '-out', join(dir, 'cert.pem'),
      ], { stdio: 'ignore' })
      const tls = {
        key: readFileSync(join(dir, 'key.pem'), 'utf8'),
        cert: readFileSync(join(dir, 'cert.pem'), 'utf8'),
      }
      const check = async (replies: Reply[], expectedStatus?: number) => {
        let requests = 0
        const server = Bun.serve({
          hostname: '127.0.0.1',
          port: 0,
          tls,
          fetch() {
            const reply = replies[Math.min(requests++, replies.length - 1)]!
            return new Response(reply.body, { status: reply.status })
          },
        })
        try {
          return await waitForTlsAppReady(
            { host: '127.0.0.1', port: server.port!, sni: 'localhost', expectedStatus },
            { timeoutMs: 300, intervalMs: 5 },
          )
        } finally {
          server.stop(true)
        }
      }
      expect((await check([unrouted, app])).status).toBe(200)
      expect((await check([{ status: 404, body: 'app says no' }], 404)).status).toBe(404)
      await expect(check([unrouted])).rejects.toThrow(/an unexpected response \(HTTP 404\)/)
      await expect(check([console200])).rejects.toThrow(/Temps console fallback \(HTTP 200\)/)
    } finally {
      rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe('setAnalyticsIdentityMode', () => {
  // A disposable project starts cookieless; the analytics and replay
  // scenarios need the proxy's visitor cookie, so they switch it first.
  test('puts the mode on the project identity endpoint', async () => {
    const calls: unknown[] = []
    const client = {
      put: async (options: unknown) => {
        calls.push(options)
        return { data: { mode: 'persistent' }, response: new Response(null, { status: 200 }) }
      },
    }
    await setAnalyticsIdentityMode(client as never, 42, 'persistent')
    expect(calls).toEqual([
      {
        url: '/projects/{project_id}/analytics/identity',
        path: { project_id: 42 },
        body: { mode: 'persistent' },
        headers: { 'Content-Type': 'application/json' },
      },
    ])
  })

  test('fails the step when the server refuses or keeps another mode', async () => {
    const refused = {
      put: async () => ({ error: { title: 'Forbidden' }, response: new Response(null, { status: 403 }) }),
    }
    await expect(setAnalyticsIdentityMode(refused as never, 42, 'persistent')).rejects.toThrow('HTTP 403')
    const unchanged = {
      put: async () => ({ data: { mode: 'cookieless' }, response: new Response(null, { status: 200 }) }),
    }
    await expect(setAnalyticsIdentityMode(unchanged as never, 42, 'persistent')).rejects.toThrow(
      'reports identity mode "cookieless"',
    )
  })
})
