// SPDX-FileCopyrightText: 2024-2026 Temps Contributors
// SPDX-License-Identifier: MIT OR Apache-2.0

import { describe, expect, test } from 'bun:test'
import { PassThrough } from 'node:stream'
import { render } from 'ink'
import { DeploymentWatcher, fetchControlPlaneReach, formatDuration } from './deployment-watcher.js'

type Answer = () => Response | Promise<Response>

async function watch(response: Answer, jobs: Answer = () => Response.json({ jobs: [] }), timeoutSecs = 4) {
  const paths: string[] = []
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    fetch(request) {
      const path = new URL(request.url).pathname
      paths.push(path)
      expect(request.headers.get('authorization')).toBe('Bearer test-token')
      if (path === '/api/projects/7/deployments/42') return response()
      if (path === '/api/projects/7/deployments/42/jobs') return jobs()
      return new Response('Unexpected route', { status: 404 })
    },
  })
  const output = new PassThrough()
  output.resume()
  let instance: ReturnType<typeof render> | undefined
  try {
    const result = await new Promise<{ success: boolean; error?: string; statusUnknown?: boolean }>((resolve) => {
      instance = render(<DeploymentWatcher projectId={7} deploymentId={42}
        timeoutSecs={timeoutSecs} apiUrl={`http://127.0.0.1:${server.port}/api`}
        apiKey="test-token" onComplete={resolve} />,
      { stdout: output as unknown as NodeJS.WriteStream, stderr: output as unknown as NodeJS.WriteStream, stdin: new PassThrough() as unknown as NodeJS.ReadStream, exitOnCtrlC: false, patchConsole: false })
    })
    return { result, paths }
  } finally {
    instance?.unmount()
    server.stop(true)
    output.destroy()
  }
}

describe('deployment watcher HTTP polling', () => {
  for (const status of [400, 401, 403, 404]) {
    test(`stops immediately on HTTP ${status}`, async () => {
      const { result, paths } = await watch(() => new Response('Cannot read deployment', { status }))
      expect(result.success).toBe(false)
      expect(result.statusUnknown).toBe(true)
      expect(result.error).toContain(`API Error ${status}: Cannot read deployment`)
      expect(paths).toEqual(['/api/projects/7/deployments/42'])
    })
  }

  test('reports a failed deployment through the project-scoped route', async () => {
    const { result, paths } = await watch(() => Response.json({ id: 42, status: 'failed', cancelled_reason: 'Bundle contains a forbidden dotfile' }))
    expect(result).toMatchObject({ success: false, error: 'Bundle contains a forbidden dotfile' })
    expect(result.statusUnknown).toBeUndefined()
    expect(paths).toEqual(['/api/projects/7/deployments/42', '/api/projects/7/deployments/42/jobs'])
  })

  test('job response errors cannot hide terminal deployment failure', async () => {
    const { result, paths } = await watch(
      () => Response.json({ id: 42, status: 'failed', cancelled_reason: 'Invalid bundle' }),
      () => new Response('invalid JSON'),
    )
    expect(result).toMatchObject({ success: false, error: 'Invalid bundle' })
    expect(paths).toHaveLength(2)
  })

  test('reports the failing job when the deployment has no reason', async () => {
    const { result } = await watch(
      () => Response.json({ id: 42, status: 'failed' }),
      () => Response.json({ jobs: [{ id: 1, job_id: 'validate', name: 'Validate', status: 'failure', error_message: 'Archive validation failed' }] }),
    )
    expect(result.error).toBe('Archive validation failed')
  })

  test('a connection that stops answering does not outlast the timeout', async () => {
    const silent = () => new Promise<Response>(() => {})
    const stalledBody = () => new Response(new ReadableStream({ start: (body) => body.enqueue(new TextEncoder().encode('{')) }))
    for (const status of [silent, stalledBody, () => new Response('restarting', { status: 503 })]) {
      const { result } = await watch(status, undefined, 1)
      // Nothing was ever read, so it may have succeeded.
      expect(result).toMatchObject({ success: false, statusUnknown: true })
      expect(result.error).toContain('did not say how it is going before the timeout: ')
    }
    const running = await watch(() => Response.json({ id: 42, status: 'running' }), undefined, 1)
    expect(running.result).toEqual({ success: false, error: 'Timeout waiting for deployment to complete' })
    const { result } = await watch(() => Response.json({ id: 42, status: 'completed' }), silent, 1)
    expect(result.success).toBe(true)
  }, 15_000)

  test('a refusal whose explanation never arrives is still a refusal', async () => {
    const { result } = await watch(
      () => new Response(new ReadableStream({ start: (body) => body.enqueue(new TextEncoder().encode('{')) }), { status: 403 }),
      undefined,
      1,
    )
    expect(result).toMatchObject({ success: false, statusUnknown: true })
    expect(result.error).toContain('API Error 403')
  })

  test('retries transient server errors and completes successfully', async () => {
    let attempts = 0
    const { result } = await watch(() => ++attempts === 1
      ? new Response('Temporarily unavailable', { status: 503 })
      : Response.json({ id: 42, status: 'completed' }))
    expect(result.success).toBe(true)
    expect(attempts).toBe(2)
  })

  for (const status of [408, 425, 429]) {
    test(`retries HTTP ${status} and completes successfully`, async () => {
      let attempts = 0
      const { result } = await watch(() => ++attempts === 1
        ? new Response('Please retry', { status })
        : Response.json({ id: 42, status: 'completed' }))
      expect(result.success).toBe(true)
      expect(attempts).toBe(2)
    })
  }
})

/** What the watcher wrote once the deployment `body` describes was over. */
async function summary(
  body: object | (() => Response),
  plugin: boolean,
  { staticFiles = false, reach }: { staticFiles?: boolean; reach?: object } = {},
): Promise<string> {
  const server = Bun.serve({
    port: 0,
    hostname: '127.0.0.1',
    fetch(request) {
      const pathname = new URL(request.url).pathname
      if (pathname.endsWith('/system/control-plane-reach')) {
        return reach ? Response.json(reach) : new Response('not found', { status: 404 })
      }
      return pathname.endsWith('/jobs')
        ? Response.json({ jobs: [] })
        : typeof body === 'function' ? body() : Response.json(body)
    },
  })
  const output = new PassThrough()
  let written = ''
  output.on('data', (chunk) => { written += String(chunk) })
  let instance: ReturnType<typeof render> | undefined
  try {
    await new Promise((resolve) => {
      instance = render(<DeploymentWatcher projectId={7} deploymentId={42} projectName="reports"
        plugin={plugin} staticFiles={staticFiles} timeoutSecs={4} apiUrl={`http://127.0.0.1:${server.port}/api`}
        apiKey="test-token" onComplete={resolve} />,
      { stdout: output as unknown as NodeJS.WriteStream, stderr: output as unknown as NodeJS.WriteStream, stdin: new PassThrough() as unknown as NodeJS.ReadStream, exitOnCtrlC: false, patchConsole: false })
    })
    // The summary is drawn with the render that follows the result. Unmount
    // before reading it, as `watchDeployment` does before it returns: with CI
    // set, Ink writes only the last frame, and only then.
    await new Promise((resolve) => setTimeout(resolve, 100))
    instance?.unmount()
    await new Promise((resolve) => setImmediate(resolve))
    return written
  } finally {
    instance?.unmount()
    server.stop(true)
    output.destroy()
  }
}

describe('what a deployment whose status is refused says', () => {
  const refused = (status: number, detail: string) => () =>
    Response.json({ title: 'API Key Scope Denied', detail }, { status })

  test('it was started, its status is unknown and why, never that it failed', async () => {
    const written = await summary(refused(403, `This API key is confined to project 7 environment 9 ${'.'.repeat(500)}`), false)
    expect(written).toContain('Deployment #42 was started, but its status could not be read')
    expect(written).toContain('API Error 403: This API key is confined to project 7 environment 9')
    expect(written).toContain('deployments:read')
    expect(written).toContain('older Temps server')
    expect(written).toContain('use a key for the whole project, or pass --no-wait')
    expect(written).toContain('It may still succeed or fail. Check it before you deploy again.')
    expect(written.replace(/\s/g, '')).not.toContain('.'.repeat(400))
    // The last frame, which stays on the screen, is not still connecting.
    expect(written.slice(written.lastIndexOf('🚀'))).not.toContain('Connecting')
    expect(written).not.toContain('Deployment failed')
  })

  test('advice about the API key is only for a refusal of the key', async () => {
    const written = await summary(refused(404, 'deployment 42 for project 7 not found'), false)
    expect(written).toContain('was started, but its status could not be read')
    expect(written).not.toContain('deployments:read')
  })

  test('a deployment that did fail still says so', async () => {
    const written = await summary({ id: 42, status: 'failed', cancelled_reason: 'Invalid bundle' }, false)
    expect(written).toContain('Deployment failed')
    expect(written).not.toContain('was started')
  })
})

describe('what a finished deployment says about its address', () => {
  const live = {
    id: 42,
    status: 'completed',
    url: 'http://reports-1.example.test',
    reachability_warning: {
      environment_id: 9,
      environment: 'reports-production',
      headline: 'Make reports-production reachable',
      reason: 'reports-production.example.test only resolves on this computer.',
      fixes: [{ kind: 'add_domain', label: 'Add a domain to this environment' }],
    },
  }

  test('a service says where it answers', async () => {
    const written = await summary(live, false)
    expect(written).toContain('URL: ')
    expect(written).toContain('http://reports-1.example.test')
    expect(written).toContain('only resolves on this computer')
  })

  test('a plugin is reached through Temps, so its own address is not offered', async () => {
    const written = await summary(live, true)
    expect(written).toContain('Deployment completed successfully')
    expect(written).not.toContain('URL: ')
    expect(written).not.toContain('reports-1.example.test')
    expect(written).not.toContain('only resolves on this computer')
  })
})

describe('what a finished deployment says about reaching Temps', () => {
  const done = { id: 42, status: 'completed' }
  const reach = {
    api_url: 'http://localho.st/api',
    state: 'not_reachable',
    cause: 'address',
    reason: 'No external URL is set for this Temps instance.',
    fix: 'Set the external URL under Settings.',
    setup_path: '/settings',
  }

  test('an app that runs in a container is told it cannot reach Temps', async () => {
    const written = await summary(done, false, { reach })
    expect(written).toContain('No external URL is set')
    expect(written).toContain('Set the external URL under Settings')
  })

  test('published files run no container, so nothing is said', async () => {
    const written = await summary(done, false, { reach, staticFiles: true })
    expect(written).toContain('Deployment completed successfully')
    expect(written).not.toContain('No external URL is set')
  })
})

describe('formatDuration', () => {
  test('reads the ISO 8601 timestamps the API sends', () => {
    expect(formatDuration('2026-11-25T10:00:00Z', '2026-11-25T10:01:05.250Z')).toBe('1m 5s')
    expect(formatDuration('2026-11-25T10:00:00Z', null, Date.parse('2026-11-25T10:00:42Z'))).toBe('42s')
  })

  test('still reads epoch seconds and milliseconds from older servers', () => {
    expect(formatDuration(1_764_064_800, 1_764_064_865)).toBe('1m 5s')
    expect(formatDuration(1_764_064_800_000, 1_764_064_830_000)).toBe('30s')
  })

  test('an unreadable timestamp gives no duration instead of NaN', () => {
    expect(formatDuration('not a date', '2026-11-25T10:01:05Z')).toBe('')
    expect(formatDuration('2026-11-25T10:00:00Z', 'soon')).toBe('')
  })
})

describe('fetchControlPlaneReach', () => {
  const reach = {
    api_url: 'http://localho.st/api',
    state: 'not_reachable' as const,
    reason: 'No external URL is set for this Temps instance.',
    fix: 'Set the external URL under Settings.',
    setup_path: '/settings',
  }

  test('asks the server with the deploy key and returns its answer', async () => {
    const seen: { url: string; authorization: string | null }[] = []
    const fetcher = (async (url: string, init?: RequestInit) => {
      seen.push({ url, authorization: new Headers(init?.headers).get('authorization') })
      return Response.json(reach)
    }) as unknown as typeof fetch
    expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', fetcher)).toEqual(reach)
    expect(seen).toEqual([
      { url: 'http://temps.test/api/system/control-plane-reach', authorization: 'Bearer test-token' },
    ])
  })

  test('says nothing when the server has no answer, so a deploy never fails on it', async () => {
    for (const status of [401, 403, 404, 500]) {
      const fetcher = (async () => new Response('no', { status })) as unknown as typeof fetch
      expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', fetcher)).toBeNull()
    }
    const broken = (async () => {
      throw new Error('connection refused')
    }) as unknown as typeof fetch
    expect(await fetchControlPlaneReach('http://temps.test/api', 'test-token', broken)).toBeNull()
  })
})
